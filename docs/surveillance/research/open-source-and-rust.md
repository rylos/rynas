# Surveillance plugin — research: open-source NVRs and the Rust ecosystem

Date: 2026-12-13. Status: research note, input to the Phase 0 architecture. Nothing here is a
decision yet; proposals are marked **Proposal**.

Scope: a native rynas plugin (`rynas-surveillance`, own `.deb`, daemon behind rynas-web, like
Photos in `../../photos/01-architecture.md`) plus an Android app. Targets: Intel J1800 (Bay
Trail-D, 2 GB, QNAP), Intel J4125 (Gemini Lake Refresh, DS920+), AMD Ryzen Embedded R1600
(DS923+). Default mode: **event-only recording driven by the cameras' own events** (ONVIF
events or vendor APIs); on-NAS motion detection as a fallback; object recognition optional and
last. Frigate stays available as a Docker app.

Facts were checked on the sources listed at the end of each section (fetched 2026-12-13);
numbers marked *estimate* are ours.

---

## 1. Summary

- **Never decode to record.** Every fast NVR (Moonfire, Frigate, go2rtc, MediaMTX, Scrypted)
  stores the camera's compressed H.264/H.265 as received. Decoding is only for thumbnails,
  motion and detection, and only on the low-resolution sub-stream.
- **Moonfire NVR is the model for storage**: raw sample data in plain files on the big disk,
  the per-frame index in SQLite, and every `.mp4`, fMP4 or MSE segment built on the fly from
  the index. It is GPL-3, so we take the design and write our own code. Its RTSP library
  **retina** is MIT/Apache-2.0 and is the clear choice for the RTSP client.
- **Frigate's model for events**: short segments, then keep or drop them based on activity;
  review items are time ranges that merge overlapping activity; a disk-full guard deletes
  the oldest footage no matter what the retention says.
- **go2rtc is the model for live view**: no transcoding, codecs negotiated per client, MSE over
  WebSocket as the reliable default, WebRTC for the lowest latency and two-way audio.
- **Recommended stack**: retina (RTSP) + h264-reader / our own small H.265 SPS parser + our own
  fMP4/MP4 writer (Moonfire-style virtual files; muxide as a fallback/reference) + SQLite +
  MSE-over-WebSocket live (str0m WebRTC in phase 2) + oxvif (ONVIF, MIT) + ffmpeg **as a
  subprocess** for export/transcode/HEVC thumbnails + openh264 (BSD-2) in-process for cheap
  H.264 sub-stream decoding for motion. No GPL in the binary.
- **Hardware fact that drives choices**: the R1600 in the DS923+ has **no integrated GPU**,
  so no VAAPI at all; the J1800 VAAPI decodes H.264 but **not HEVC**; only the J4125 decodes
  HEVC (8/10-bit) in hardware. So: no transcoding in the default path, ever.

---

## 2. Existing projects: architecture and lessons

### 2.1 Moonfire NVR (Rust) — study in depth

- License **GPL-3.0-or-later** (OpenSSL exception). Pre-1.0, no on-disk compatibility
  guarantees. Rust server + JS UI. Records H.264 over RTSP without decoding; about six
  1080p30 streams on a Raspberry Pi 2 at under 10% CPU. No motion detection, no TLS, console
  configuration. Uses retina for RTSP.
- **Storage format** (design/schema.md):
  - Streams cut into **1-minute recordings** whose boundaries don't show at playback/export.
  - **Sample file directory** (on the big disk): one file per recording holding only the
    concatenated compressed samples: the content of an MP4 `mdat`, no framing. Not playable
    alone. Each directory has a 512-byte `meta` file (db uuid, dir uuid, open ids), mirrored
    in the database, to catch swapped mounts, wrong backups, two writers (`flock`).
  - **SQLite** (WAL, ideally on flash): `recording` rows with `start_time_90k`,
    `duration_90k` (90 kHz timebase = RTP video clock), sample count, `video_sample_entry_id`
    (the `avcC`/SPS blob, shared by many recordings), and a compact **`video_index`**: per
    frame two varints (zigzag delta of duration with the key-frame bit, zigzag delta of size
    from the previous frame of the same kind). About **4 KB per camera-minute at 30 fps**,
    ~1 GB for six camera-months. From this index `stts`/`stsz`/`stss` are rebuilt.
  - **Durability order**: write file `O_EXCL` → `fsync` file → `fsync` dir → insert row.
    Delete: row → `garbage` row → `unlink` → `fsync` dir → delete garbage row (batched).
    After a crash the in-progress minute is discarded (accepted loss). Startup checks presence
    with one `readdir` (19 s for 0.5 M files / 5.9 TB).
  - **Staggered rotation** across streams (cam A :00, cam B :15, …) to avoid seek bursts;
    their seek budget estimate: 16 recording + 4 playback streams ≈ 20 seeks/min, < 1% disk
    time.
- **Playback API** (ref/api.md):
  - `view.mp4?s=START-END@OPEN.REL_START-REL_END`: one MP4 for any time range, assembled
    from several recordings, with ETag and **HTTP Range** support; start not on a key frame →
    start at the previous key frame plus an edit list. Optional subtitle track with the
    wall-clock time.
  - `view.m4s` + `init/<id>.mp4`: MSE media segments; headers give timestamp offsets
    (`X-Prev-Media-Duration`, `X-Runs`) so the client can lay segments on a timeline.
  - `recordings` list coalesces adjacent recordings of one RTSP session into runs; `days=true`
    gives per-day totals for the calendar.
  - **Live**: `live.m4s` is a **WebSocket**; each binary message = small HTTP-like header +
    one fMP4 media segment (one GOP or frame batch), first one starts on an IDR. JSON text
    messages report `drop` (slow client → jump to the latest key frame) and `error`.
    WebSocket was chosen over `multipart/mixed` because of the browser's 6-connections-per-host
    limit on HTTP/1.1.
  - **Signals**: time-series of states (e.g. motion on/off) with `times90k/signalIds/states`
    arrays; external tools write predictions ahead of time and refresh them.
- **Lessons**: (1) metadata in SQLite + raw samples in files gives tiny write amplification
  and lets us produce any container on demand (MP4, fMP4, HLS) without storing it twice;
  (2) one-minute files are a good unit for retention and recovery; (3) the 90 kHz timebase
  everywhere avoids rounding; (4) the live WebSocket protocol with explicit `drop` handling
  is simple and robust; (5) weak points to avoid: no H.265 in the recorder (H.264 only),
  experimental live view, no audio recording, GPL.

Sources: <https://github.com/scottlamb/moonfire-nvr>,
<https://github.com/scottlamb/moonfire-nvr/blob/master/design/schema.md>,
<https://github.com/scottlamb/moonfire-nvr/blob/master/ref/api.md>

### 2.2 Frigate (Python + ffmpeg + go2rtc)

- License MIT. One ffmpeg process per camera input role (`record`, `detect`, `audio`).
- **Recording**: ffmpeg copies the stream (no re-encode) into **10-second segments** in a
  cache (`/tmp/cache`, tmpfs); a maintainer process validates them and moves to disk only the
  ones the retention policy wants; layout
  `/media/frigate/recordings/YYYY-MM-DD/HH/<camera>/MM.SS.mp4` (UTC). Pre/post capture per
  alert/detection (default 5 s, pre max 60 s) snap to segment boundaries.
- **Retention**: continuous days, motion days, alert days, detection days, each with a mode
  (`all`, `motion`, `active_objects`); overlapping segments shared, not duplicated; exports
  never expire. **Disk-full guard**: when less than ~1 hour of recording headroom remains (at
  the current bitrate) it deletes the oldest recordings regardless of retention.
- **Review items** (0.14+): a time range where any tracked objects were active; overlapping
  objects merge into one item; items of one camera never overlap; marked reviewed per user;
  split into **alerts** (e.g. person, car) and **detections** (the rest). Manual events can be
  created through the API (useful for external triggers).
- **Live**: delegated to go2rtc (WebRTC, MSE, jsmpeg fallback).
- **Lessons**: the cache-then-promote pattern is how to do event-only recording with
  pre-roll using files; we do the same in RAM (a GOP-aligned ring buffer), which saves the
  tmpfs copy and lets the disks sleep. Review items are the right UX unit (not raw events).
  The disk-full guard is mandatory. Downsides: 10 s pieces as separate MP4 files with their
  own `moov` are many small files and coarse pre-roll; Python + per-camera ffmpeg is heavy on
  2 GB.

Sources: <https://docs.frigate.video/configuration/record>,
<https://docs.frigate.video/configuration/review>

### 2.3 go2rtc (Go)

- License MIT. A media router: inputs RTSP, RTMP, ONVIF, WebRTC, HomeKit, many vendor
  protocols (Tapo, Wyze, Xiaomi, Tuya, Ring, ISAPI, DVRIP); outputs RTSP, WebRTC, MSE, HLS,
  MJPEG/JPEG snapshots, HomeKit, RTMP.
- **No transcoding unless necessary**; ffmpeg only on demand. Small built-in conversions:
  PCM → FLAC for MSE/HLS, PCMA/PCMU resampling for WebRTC.
- **Per-client codec negotiation**: for WebRTC and MSE the browser reports what it can decode
  (SDP / `MediaSource.isTypeSupported`) and go2rtc picks a matching track from any source of
  the stream (e.g. main H.265 for Safari, sub H.264 for Firefox).
- **Browser matrix it documents**: WebRTC H.265 only on Chrome/Edge 136+ and Safari 18+;
  MSE H.265 on Chrome/Edge (hardware decoder required on Linux/Windows) and Safari; Firefox
  H.264 only; iPhone Safari has MSE (ManagedMediaSource) only from iOS 17.1, otherwise HLS.
  Its advice: H.264 for broad compatibility.
- **Two-way audio**: browser mic (HTTPS required) → WebRTC Opus/PCMA → camera back-channel
  (ONVIF RTSP backchannel, ISAPI, vendor protocols).
- **Lessons**: (1) one upstream connection per camera stream, fanned out to all consumers
  (recorder, live viewers, detector) — never one camera connection per viewer; (2) MSE
  over WebSocket is the robust default (works through any HTTPS reverse proxy, no UDP/ICE),
  WebRTC is the low-latency/two-way path; (3) prefer the sub-stream automatically for clients
  that cannot decode the main codec instead of transcoding.

Source: <https://github.com/AlexxIT/go2rtc>

### 2.4 MediaMTX (Go)

- License MIT. Media router: RTSP, RTMP, HLS/LL-HLS, WebRTC (WHIP/WHEP), SRT, MoQ.
- **Recording** to fMP4 (or MPEG-TS) segments: `recordPath`, `recordPartDuration` (parts
  flushed to disk, ~1 s) and `recordSegmentDuration` (file length, e.g. 1 h). A **playback
  server** lists recordings and serves any time range by concatenating segments into a single
  fMP4 on the fly. Hooks run commands on publish/read.
- **Lessons**: fMP4 with periodic `moof` parts is crash-safe without a separate index (a
  torn file loses at most one part). It is the alternative to the Moonfire design: self-
  describing files, simpler recovery, slightly bigger files and no compact index for fast
  timeline queries. See §4.2 for the choice.

Source: <https://github.com/bluenviron/mediamtx> (recording parameter names from the
MediaMTX docs, <https://mediamtx.org/docs/>)

### 2.5 Viseron (Python)

- License MIT. Component-based ("cameras", "motion", "object detector", "storage" are all
  components). Records **short fragmented MP4 segments (`.m4s`)** and serves playback by
  generating **HLS playlists on request** from its database; downloads are muxed to `.mp4`.
  Event recordings (motion/object, grouped within 2 min), continuous recordings, manual
  recordings; retention by `max_age` (events) and `max_size` (continuous) per camera;
  **storage tiers** (e.g. SSD first, then moved to HDD by age/size); cron-like recording
  schedules.
- **Lessons**: HLS playlists generated from the DB are an easy, standard playback path for
  any player (useful for Android/Media3 and Safari); tiers are a nice later feature (record
  to SSD, migrate to HDD in batches → HDDs sleep longer).

Sources: <https://github.com/roflcoopter/viseron>,
<https://viseron.netlify.app/docs/documentation/configuration/recordings>

### 2.6 ZoneMinder (C++/Perl) and Shinobi (Node.js)

- ZoneMinder (GPL-2.0): historically decoded every frame and stored JPEGs, with motion
  analysis on full-resolution frames; later versions added H.264 passthrough storage. Lesson:
  full-frame decode on every camera is what makes old NVRs need big CPUs. Its zone/mask
  model (polygons, min/max area, alarm frame count) is still a good reference for motion
  settings.
- Shinobi (Node.js, own license files `LICENSE`/`COPYING` — not a plain permissive license,
  do not reuse code; moved to GitLab): spawns one ffmpeg per monitor, stores segments, offers
  "event-based recording" with pre-buffer by keeping a short segment rolling. Lesson: the
  ffmpeg-per-camera model is easy but RAM-hungry and hard to make crash-proof.

Sources: <https://zoneminder.com/>, <https://github.com/ShinobiCCTV/Shinobi>

### 2.7 Scrypted (TypeScript)

- Licenses vary per directory ("see individual project directories"); NVR plugin is
  commercial. **Rebroadcast/Prebuffer plugin**: keeps one connection to each camera, buffers
  recent video (default prebuffer on the high stream for HomeKit Secure Video) and uses it to
  make live view start instantly and to give clips a pre-roll; picks the best stream per
  consumer (local/remote/low-res).
- **Lessons**: (1) *instant live start*: send the viewer the buffered data from the last
  key frame, so the first picture appears at once instead of waiting up to one GOP; (2) the
  same RAM prebuffer serves event pre-roll. We get both from one per-stream ring buffer.

Sources: <https://github.com/koush/scrypted>,
<https://npmjs.com/package/@scrypted/prebuffer-mixin>

### 2.8 Other Rust NVRs

| Project | License | Notes |
|---|---|---|
| Moonfire NVR | GPL-3.0+ | §2.1 |
| SentryShot (Rust rewrite of OS-NVR) | GPL-2.0+ | active (v0.3.11, 2026-04-27); 24/7 recording to a custom database, live < 2 s delay, TFLite detection, plugin folder; worth reading for its HLS live/plugin approach, not reusable code |
| RustNVR | (check) | small; H.264/H.265 recording without transcode |
| retina-record (strawlab) | MIT/Apache | CLI: RTSP → MP4 with retina, good minimal example of retina + MP4 writing |
| neolink | AGPL-3.0 | Reolink Baichuan protocol → RTSP bridge; protocol reference only |

Sources: <https://codeberg.org/SentryShot/sentryshot>,
<https://github.com/Guiyomee/RustNVR>, <https://lib.rs/crates/retina-record>,
<https://github.com/vfdev-5/neolink>

---

## 3. Rust crates by component

Legend: ✅ recommended, ◐ usable/fallback, ✗ avoid (license or fit).

### 3.1 RTSP client and bitstream parsing

| Crate | License | Status | Fit |
|---|---|---|---|
| ✅ **retina** 0.4.22 (2026-11-12) | MIT/Apache-2.0 | production in Moonfire; API not yet 1.0; tokio | H.264 (incl. multiple SPS/PPS, intra refresh), **H.265**, MJPEG; AAC, Opus, G.711/G.723/L16; ONVIF metadata track; **ONVIF backchannel** (two-way audio); ONVIF replay; Basic/Digest auth; TCP interleaved (UDP experimental); "works around brokenness in cheap cameras". Limits: no reorder buffer (fine over TCP), light tests. |
| ◐ gstreamer-rs (rtspsrc) | MIT/Apache wrapper, LGPL GStreamer | mature | heavy dependency tree and RAM; unnecessary for passthrough |
| ✗ ffmpeg as RTSP client | LGPL/GPL | mature | one process per stream, no frame-level control |
| ✅ **h264-reader** | MIT/Apache | used by retina | SPS/PPS parsing, NAL splitting, `avcC` building |
| ◐ H.265 parsing | — | no clear winner | we need only VPS/SPS/PPS → `hvcC` + width/height/profile and IRAP detection; ~300 lines of our own code (Exp-Golomb) is less risk than a young crate. scuffle-h265 (MIT/Apache) exists as a reference |
| AAC/G.711 | — | trivial | AAC: carry `AudioSpecificConfig` into `esds`; G.711: µ/A-law tables (a few lines) when we need PCM/Opus for WebRTC or MP4 (MP4 can't carry G.711 well in browsers → see §3.3) |

Notes: retina gives us `VideoFrame`s with 90 kHz timestamps, `is_random_access_point`, and
new parameters on change: exactly the input for a Moonfire-style index. Keep one retina
session per **camera stream**, never per consumer.

Sources: <https://github.com/scottlamb/retina>, <https://docs.rs/crate/retina/latest>

### 3.2 Recording container and segment layout

Options:

| Option | Pros | Cons |
|---|---|---|
| **A. Moonfire layout**: raw samples file per ~1 min + compact index in SQLite; MP4/fMP4/HLS generated on the fly | smallest writes (only payload goes to the HDD; index is ~2 bytes/frame on the system disk); exact, fast seek (index in RAM/SQLite); any container on demand; easy cut at any frame | files not playable without the DB; we write the MP4 builder ourselves (Moonfire's `mp4.rs` is the reference, GPL → re-implement); crash loses the open minute unless we checkpoint |
| **B. fMP4 files** (MediaMTX/Viseron): `moov` init + `moof/mdat` parts every 1 s, file per 1–10 min | self-describing, playable with any tool, crash loses ≤ 1 part, simple to write | timeline needs a DB anyway; per-part `moof` overhead (small); seeking inside a file needs parsing `moof`s (or a side index) |
| **C. Frigate style**: separate 10 s MP4 files | trivial with ffmpeg | many small files, coarse pre/post roll, rewrite on promotion |

**Proposal: B + index in SQLite** ("fMP4 on disk, Moonfire-style index in the DB"). It keeps
Moonfire's speed (seek and timeline from SQLite, MP4/HLS built from byte ranges) while files
stay self-describing and recoverable without the DB (important for a NAS: users copy folders,
restore backups, and we must rebuild the index after a DB loss). Concretely:

- One file per **event clip piece**, max 60 s (event-only) or 60 s rotation (continuous),
  `.../<camera>/<stream>/YYYY/MM/DD/HHMMSS-<id>.mp4`; init (`ftyp`+`moov` with `avcC`/`hvcC`
  and the AAC/Opus track) at the head, then one `moof`+`mdat` per **GOP** (or per 1 s when
  GOPs are long), written with one `write` per fragment.
- SQLite row per file: start/end 90k, byte size, sample entry id, and a compact per-fragment
  index (byte offset, start time, duration) — not per frame; per-frame data lives in the
  `trun` boxes and is read only when cutting inside a GOP.
- Playback: `view.mp4` (progressive, built from fragments: a new `moov` with
  `stts/stsz/stco` computed from the `trun`s + Range over the existing `mdat` bytes, like
  Moonfire), HLS fMP4 playlists (`EXT-X-MAP` = init, each `moof+mdat` = a byte-range segment:
  **no remux at all**), and MSE segments (direct byte ranges).
- Durability: `fdatasync` at file close and every N seconds (e.g. 10 s) — not per fragment;
  on start-up, scan the tail of the last open file and truncate to the last complete
  fragment, then insert its row. A crash loses at most a few seconds.

MP4 writer crates:

| Crate | License | Notes |
|---|---|---|
| ◐ **muxide** 0.5.0 (2026-10-19) | MIT/Apache-2.0 | pure Rust, H.264/H.265/AV1 + AAC/Opus, fragmented mode, only needs `Write`; young (single author, used by CrabCamera). Good to bootstrap or as a test oracle |
| ◐ mp4forge 0.8 | MIT/Apache-2.0 | box read/write incl. fMP4 structures; useful for parsing on recovery |
| ◐ mp4 (alfg/mp4-rust) | MIT | reader/writer, fMP4 support limited, slow maintenance |
| ✗ mp4e (yanked versions), mp4_muxer (no fMP4), iso-bmff (alpha) | — | — |
| ✅ **own writer** | ours | the boxes we need are few (`ftyp moov mvhd trak tkhd mdia mdhd hdlr minf vmhd/smhd stbl stsd(avc1/hvc1/mp4a/Opus) mvex trex moof mfhd traf tfhd tfdt trun mdat`, plus `stts stss stsz stco/co64 edts/elst` for progressive export): ~1500 lines, zero-copy (`writev` header + payload `Bytes`), full control over `hvc1` vs `hev1` (Safari needs `hvc1`) |

**Proposal**: own writer (crate `rynas-mp4`, also usable by Photos for video posters later),
validated in tests against muxide, ffprobe and Media3/Chrome.

Write amplification and disk rules (all targets use btrfs volumes in rynas):

- Recordings in a **dedicated btrfs subvolume excluded from snapshots and from Hyper-Backup-
  like jobs by default** (snapshots would keep deleted video alive and fill the volume).
- `compression=none` property on that subvolume (video doesn't compress; avoids CPU).
- Write in big chunks (one fragment = 100 KB–2 MB), no per-frame `write`; `fdatasync`
  seldom; COW is fine for append-only files. Optionally `chattr +C` (nodatacow) — loses
  checksums; not by default.
- SQLite (WAL) on the system SSD/volume, not on the recording disk; batch inserts.
- **Event-only + RAM prebuffer means the HDDs can spin down between events**: nothing is
  written until an event starts (fits the "a riposo consuma poco" rule). Continuous mode is
  where a later SSD tier (Viseron-style) helps.
- Retention: delete whole files oldest-first per camera by age and by quota; disk-full guard
  à la Frigate (keep ≥ N minutes of headroom at current total bitrate). Deletes in a batch,
  one directory `fsync` per batch.

Sources: <https://docs.rs/crate/muxide/latest>, <https://docs.rs/crate/mp4forge/latest>,
Moonfire schema above, MediaMTX recorder above.

### 3.3 Live to browser and Android

Upstream cost is fixed (one RTSP session per stream). Per viewer the cost is only copying
`Bytes` refs and writing to a socket: remux to fMP4 is a few µs per frame; *estimate*
< 0.5% of one J1800 core per 1080p viewer. Transcoding is the only expensive thing and must
stay out of the default path.

| Path | Latency | Per-viewer CPU | Pros | Cons |
|---|---|---|---|---|
| ✅ **MSE over WebSocket (fMP4)** | ~0.3–1 s (frame-by-frame fragments) | negligible (remux) | passes any HTTPS reverse proxy and rynas-web's plugin proxy (needs WebSocket upgrade support in the proxy), TCP only, no ports to open, works for remote access; H.264 everywhere; H.265 in Chrome/Edge (with hardware decoder) and Safari | not on old iPhones (< iOS 17.1); no two-way audio; head-of-line blocking on bad links → handle `drop` like Moonfire |
| ◐ **WebRTC (str0m)** phase 2 | 0.1–0.3 s | low (SRTP encrypt) | lowest latency, two-way audio (mic → camera backchannel), Opus/PCMA/PCMU natively | UDP + ICE: on LAN fine; remote needs STUN/TURN or a single UDP port forward; AAC must be transcoded to Opus (or use camera G.711); H.265 only Chrome 136+/Safari 18+ |
| ◐ **LL-HLS / HLS fMP4** | HLS 4–10 s, LL-HLS ~1–2 s | negligible; playlists cheap | standard for Safari/iOS and **Media3**; HTTP caching; same segments as playback | latency; LL-HLS blocking playlist reloads add server complexity |
| ✗ MJPEG / jsmpeg | — | needs decode+encode | — | CPU per viewer |

WebRTC crates:

| Crate | License | Notes |
|---|---|---|
| ✅ **str0m** 0.26 | MIT/Apache-2.0 | Sans-I/O (we own the UDP socket; single-port server mode is natural), no internal threads; RTP mode for forwarding packets (SFU-style) or frame API; codecs H.264, **H.265 since 0.16**, H.266, VP8/VP9, Opus, PCMA/PCMU, G.722; crypto default aws-lc-rs (alternatives rust-crypto, openssl); in production as SFU at Lookback; no TURN client (not needed server-side) |
| ◐ webrtc-rs 0.20 | MIT/Apache-2.0 | rewritten as Sans-I/O `rtc` core + async layer (stable 0.20 early 2026), W3C-like API; bigger, younger rewrite; 0.17 line maintenance-only |

H.265 in browsers (2026): Chrome/Edge play HEVC (MSE and `<video>`) on Linux/Windows **only
with a hardware decoder**, by default on macOS/Android/ChromeOS; Firefox 137+ on Linux via
system ffmpeg/VA-API and on Android with hardware, Windows 134+; Safari yes (`hvc1` tag).
**Policy**: probe with `MediaSource.isTypeSupported('video/mp4; codecs="hvc1.1.6.L120.90"')`;
if not supported, serve the camera's **H.264 sub-stream** (most cameras can set the sub-stream
to H.264 even when the main is H.265), and say so in the UI ("main stream is H.265; this
browser can't decode it; showing the sub-stream"). Optional on-demand transcode only on
J4125-class hardware via ffmpeg + VAAPI, off by default.

Android app:

- **Media3 ExoPlayer RTSP** supports only **H.264 (SPS/PPS in SDP), AAC, AC3**; no H.265,
  no G.711; UDP default with TCP fallback. Also RTSP to the NAS is LAN-only (no HTTPS
  proxy, credentials in the URL). → not the main path.
- **Recommended**: playback through **HLS fMP4** (Media3 HLS supports fMP4, H.264, and H.265
  where the device decodes it — practically all Android devices since ~2016 have HEVC
  hardware) using the same byte-range segments as the web; live through **LL-HLS** or, for
  lower latency, a custom Media3 `DataSource` reading our **WebSocket fMP4** stream and
  feeding `FragmentedMp4Extractor` (same protocol as the browser; one server code path).
  WebRTC on Android (libwebrtc AAR, ~10 MB) only if two-way audio is wanted in phase 2.
- Push of events: the app already talks to rynas-web; use a long-lived WebSocket/SSE while
  in foreground and UnifiedPush/ntfy-style push (no Google dependency) for background
  notifications; snapshot attached to the notification.

Sources: <https://github.com/algesten/str0m>, str0m CHANGELOG
<https://raw.githubusercontent.com/algesten/str0m/main/CHANGELOG.md>,
<https://docs.rs/crate/webrtc/0.20.0>, <https://github.com/AlexxIT/go2rtc>,
<https://developer.android.com/media/media3/exoplayer/rtsp>, <https://caniuse.com/hevc>,
<https://bugzilla.mozilla.org/show_bug.cgi?id=1894818>,
<https://groups.google.com/a/chromium.org/g/blink-dev/c/3h8lL8a377c>

### 3.4 ONVIF

Needed: WS-Discovery (UDP multicast 239.255.255.250:3702, Probe/ProbeMatch), Device
(GetCapabilities/GetServices, time, info), Media/Media2 (profiles, `GetStreamUri`,
`GetSnapshotUri`), PTZ (continuous move, presets), Events (motion, tamper, line crossing, IO).

| Crate | License | Status | Notes |
|---|---|---|---|
| ✅ **oxvif** 0.18.0 (2026-11-19) | MIT | very active, on crates.io | discovery (interface-aware), device, Media1+Media2 (H.264/H.265, snapshot URI), PTZ (move/stop/presets/tours/home/status), imaging, **events: PullPoint subscribe/renew/unsubscribe and continuous stream**; reqwest + optional rustls. Young (single maintainer) → wrap behind our own trait so we can replace it |
| ◐ onvif-rs (lumeohq) | MIT | git dependency only, no crates.io releases, slow | all types generated from the WSDL/XSD (huge compile), tokio only; OpenSSL 1.0 workaround notes |
| ◐ own minimal SOAP client | ours | — | the subset above is ~15 operations; quick-xml + WS-Security UsernameToken digest; a sane fallback |

Events: **PullPoint vs Basic Notification**:

- *Basic Notification* (WS-BaseNotification, camera POSTs to our HTTP endpoint): the camera
  must reach the NAS (firewall rule, our own HTTP listener on the LAN, plain HTTP), many
  cameras implement it badly. Lowest latency.
- *PullPoint* (`CreatePullPointSubscription` + long-poll `PullMessages` with a timeout of
  e.g. 30–60 s, `Renew` before termination): outbound from the NAS only, works through NAT
  and our firewall, supported by every Profile S/T camera. Latency is ~immediate because the
  pull is a long-poll. **Proposal: PullPoint by default**, Basic Notification as option.
- Topics to map (vendor-dependent): `tns1:RuleEngine/CellMotionDetector/Motion`
  (`IsMotion`), `tns1:VideoSource/MotionAlarm` (`State`), `tns1:RuleEngine/FieldDetector`,
  `LineDetector/Crossed`, `tns1:VideoSource/GlobalSceneChange/ImagingService` (tamper),
  `tns1:Device/Trigger/DigitalInput`, Profile M analytics (`tns1:RuleEngine/
  ObjectDetection/Object`, `HumanDetect`, `VehicleDetect`). Keep a per-model topic map;
  log unknown topics in a debug view so users can map them.
- Also available without ONVIF events: the RTSP **ONVIF metadata track** (retina parses it)
  carries the same event XML in-band — a good fallback for cameras whose PullPoint is broken.
- **Vendor APIs** (adapters later): Hikvision ISAPI `/ISAPI/Event/notification/alertStream`
  (multipart long-poll), Dahua/Amcrest `cgi-bin/eventManager.cgi?action=attach`, Reolink
  HTTP API / Baichuan, Axis VAPIX event stream. Same internal event type.

Sources: <https://docs.rs/crate/oxvif/latest>, <https://github.com/smiti1642/oxvif>,
<https://github.com/lumeohq/onvif-rs>, ONVIF core spec
<https://www.onvif.org/specs/core/ONVIF-Core-Specification.pdf>

### 3.5 Decoding for thumbnails, motion, detection

Hardware on our targets:

| CPU | iGPU / VAAPI | H.264 HW decode | HEVC HW decode |
|---|---|---|---|
| J1800 (Bay Trail-D) | HD Graphics (Gen7), i965 driver | yes | **no** |
| J4125 (Gemini Lake R) | UHD 600, iHD/i965 | yes | yes (8/10-bit) |
| R1600 (Ryzen Embedded) | **none** | no | no |

So the design cannot rely on VAAPI. Options:

| Option | License | Fit |
|---|---|---|
| ✅ **No decode at all for thumbnails**: ONVIF `GetSnapshotUri` (JPEG from the camera) at event start | — | zero CPU; JPEG is the best quality; fallback below when the camera has no snapshot |
| ✅ **ffmpeg subprocess** (`-skip_frame nokey`, decode one key frame → JPEG/WebP) | ffmpeg is a separate program (Debian: GPL build) → no license effect on our binary | already used by Photos; covers H.265, VAAPI with `-hwaccel vaapi` where present; used for export transcode too |
| ✅ **openh264** crate 0.9.10 | BSD-2 (wrapper and bundled Cisco source, compiled in) | in-process H.264 software decode of the **sub-stream** for motion (and key frames for thumbnails); 1080p ≈ 2.8 ms/frame on a 7950X3D with nasm → *estimate* 640×360 at 5 fps costs a few % of one J1800 core. H.264 only (Constrained Baseline/Main-ish; High profile with CABAC is supported for decoding in recent OpenH264 but check interlace/10-bit limits). Patent note: compiling from source loses Cisco's patent-license coverage of their binary; acceptable for Debian (ffmpeg ships H.264 decoders too) but note it |
| ◐ ffmpeg bindings (ffmpeg-next / rsmpeg) | wrapper WTFPL/MIT, but links libav* — **Debian builds ffmpeg with `--enable-gpl`**, so linking makes our binary depend on GPL libraries | avoid in-process; subprocess instead |
| ◐ cros-codecs 0.0.6 + cros-libva 0.0.13 | BSD-3 style (ChromiumOS; verify the LICENSE file) | VAAPI decode H.264/H.265/VP8/VP9/AV1 in Rust; immature (0.0.x, docs build failing), needs libva ≥ 1.20 (Debian 12 has 2.17, ok); only helps J1800 (H.264) and J4125 → phase 3 at best |
| ✗ GStreamer | LGPL | heavy |

HEVC sub-streams on the R1600 (no HW): pure software HEVC decode needs libde265 (LGPL) or
ffmpeg → subprocess ffmpeg at low fps (`-r 5 -s 320x180 -f rawvideo gray`), piped Y plane
to our motion code. Acceptable because it's only the fallback path.

Sources: <https://docs.rs/crate/openh264/latest>, <https://docs.rs/crate/cros-libva/latest>,
<https://docs.rs/crate/cros-codecs/latest>, <https://github.com/chromeos/cros-libva>

### 3.6 Motion detection fallback (when the camera has none)

Order of cheapness:

1. **Bitstream heuristic, no decode**: P-frame size vs a running average per stream; a
   sustained jump (e.g. > 2–3× for > 0.5 s) means scene change/motion. Costs nothing; noisy
   at night (sensor noise raises sizes; IR switching triggers). Use as a *pre-filter* that
   wakes the real detector, or as a "low-power" mode.
2. **Decoded sub-stream, luma only** (the classic used by Frigate/ZoneMinder, simplified):
   - decode sub-stream at 2–5 fps (openh264 for H.264, ffmpeg pipe for H.265); take only the
     Y plane (no YUV→RGB), downscale by box filter to ~160×90 or 320×180;
   - optional blur (3×3 box) to kill sensor noise;
   - background = exponential moving average (`bg += (f - bg) >> k`), diff = `|f - bg|`;
     threshold (adaptive to noise: per-pixel mean abs deviation, or global percentile);
   - apply user **mask** (polygons rasterized once to a bitmap) and **zones**;
   - changed-pixel ratio + connected components / grid cells (e.g. 16×9 cells) → min area,
     max area (ignore global changes: IR switch, lights → reset background);
   - hysteresis: motion starts after N consecutive positive frames, ends after M seconds
     quiet.
   With SIMD (`u8` saturating ops, auto-vectorised) 160×90 is ~15 k pixels → microseconds per
   frame; decode dominates.
3. **Object detection** (last, optional): only on frames where motion was found, small model
   (e.g. YOLO-n / SSD-MobileNet ONNX via tract, which Photos already uses) on ≤ 320×320
   crops; on J1800 expect ~1 s/inference (*estimate*) → only for confirming person/vehicle
   on events, never per frame. Coral/OpenVINO later.

Sources: Frigate motion docs <https://docs.frigate.video/configuration/motion_detection>,
ZoneMinder zones <https://zoneminder.readthedocs.io/en/latest/userguide/definezone.html>

---

## 4. Recommended stack

| Part | Choice | Why | Risk / mitigation |
|---|---|---|---|
| RTSP | **retina** | the only mature Rust RTSP client for cameras; MIT/Apache; H.265, AAC, G.711, backchannel, metadata track | pre-1.0 API, one main maintainer → pin version, wrap in our `CameraSource` trait, contribute fixes upstream |
| H.264/H.265 params | h264-reader + own small HEVC SPS parser | small, permissive | HEVC edge cases → fuzz with camera captures |
| Container | **own fMP4 writer (`rynas-mp4`)**, fMP4 on disk + index in SQLite; MP4/HLS/MSE generated from byte ranges | max speed, low writes, self-describing files | bugs in box writing → test against ffprobe, Chrome MSE, Safari, Media3; muxide as oracle |
| DB | SQLite (rusqlite, WAL), like Photos | proven in rynas | — |
| Live web | **MSE over WebSocket** (Moonfire-like protocol) | no ports, through rynas-web, works remote, negligible CPU | needs WebSocket in the plugin proxy (check `rynas_web::plugins` streams upgrades) |
| Live low-latency/two-way | **str0m** (phase 2) | Sans-I/O, MIT/Apache, H.265 support, single UDP port | NAT/remote; Opus encode for AAC cameras (use camera G.711 or `opus` crate → libopus BSD) |
| Android | Media3 HLS (playback, live LL-HLS) + custom WebSocket fMP4 `DataSource` for low-latency live | one server protocol; HEVC on phones | custom DataSource code in the app |
| ONVIF | **oxvif** behind our trait; own SOAP fallback | MIT, active, PullPoint + PTZ + Media2 | young crate → trait + recorded SOAP fixtures in tests |
| Events | PullPoint default; metadata-track fallback; vendor adapters (ISAPI, Dahua, Reolink) later | outbound-only, robust | per-vendor topic quirks → topic map + debug view |
| Snapshots | ONVIF snapshot URI; else ffmpeg subprocess on a key frame | zero CPU | — |
| Motion fallback | openh264 (H.264 sub-stream) / ffmpeg pipe (H.265) + luma EMA diff | cheap, permissive | night noise → adaptive threshold, IR reset |
| Detection | tract ONNX on motion frames only (optional, later) | reuse Photos' stack | slow on J1800 → off by default |
| Export/transcode | ffmpeg subprocess (VAAPI where present) | no GPL in binary | — |

No GPL/AGPL in our binary: retina, h264-reader, str0m, oxvif, openh264 (BSD-2), rusqlite
(MIT, SQLite public domain), tract (MIT/Apache) are all permissive; ffmpeg is only executed.

---

## 5. Draft component architecture

### 5.1 Packaging and processes

```
browser / Android ─HTTPS/WSS─ rynas-web ─Unix socket─ rynas-survd (user rynas-surv)
                               session, CSRF,          │
                               device token,            ├─ tokio runtime (I/O)
                               WebSocket proxy          │   ├─ per camera: ONVIF event task (PullPoint loop)
                                                        │   ├─ per stream: retina session task ──▶ StreamHub
                                                        │   ├─ API (axum), live WS fan-out, HLS
                                                        │   └─ WebRTC UDP task (str0m, phase 2)
                                                        ├─ writer thread per recording volume (blocking I/O)
                                                        ├─ DB thread (SQLite writer, batched)
                                                        ├─ motion worker pool (1–2 threads, nice, lazy)
                                                        └─ ffmpeg subprocesses (snapshot fallback, export, transcode)
```

- Own `.deb` `rynas-surveillance`, manifest in `/usr/share/rynas/plugins/surveillance/`,
  socket `/run/rynas/plugins/surveillance.sock`, same plugin contract as Photos.
- Unlike Photos it **stays resident while at least one camera is enabled** (no `idle_exit`):
  RTSP sessions and the prebuffer must run. With no cameras enabled: socket-activated and
  idle-exit like Photos.
- systemd limits: `MemoryHigh`/`MemoryMax` sized by camera count (*estimate*: base 30 MB +
  per stream ~5 MB + prebuffer), `CPUWeight=50` (recording must not starve, but Samba/UI
  win), `IOWeight` high enough for writes, `Nice=5`. Hardening like Photos
  (`ProtectSystem=strict`, `ReadWritePaths=` the recordings subvolume(s) + state), but
  **network allowed** (cameras); optional Landlock.
- Camera credentials: stored encrypted (rynas secret store), never sent to the browser; the
  plugin is the only one talking to cameras (cameras can then be blocked from the WAN by the
  rynas firewall).

### 5.2 Data flow per stream

```
camera ─RTSP/TCP─▶ retina ─▶ Frame{Bytes, pts90k, key, params} ─▶ StreamHub
                                                                   │  (Arc frames, tokio broadcast)
                                         ┌─────────────────────────┼───────────────────────────┐
                                         ▼                         ▼                           ▼
                              Prebuffer ring (GOP-aligned,   Live viewers (WS fMP4 /       Motion (sub-stream only,
                              RAM, N s, per main stream)     WebRTC RTP / LL-HLS parts)    when no camera events)
                                         │                                                     │
                     event start ────────┤◀──── EventBus ◀── ONVIF PullPoint / metadata / vendor / motion / manual API
                                         ▼
                              Recorder: fMP4 fragments ─▶ writer thread ─▶ volume/<cam>/<stream>/…mp4
                                         └─▶ DB thread: recording rows, fragment index, event rows, review items
```

- **Prebuffer**: per recorded stream, a ring of complete GOPs covering `pre_roll` (default
  5 s, max 30 s); *estimate* 4 cameras × 4 Mbit/s × 10 s ≈ 20 MB — fine on 2 GB. Doubles as
  "instant first frame" for new live viewers (send from the last key frame).
- **Recorder state machine**: Idle → (event) Recording [flush prebuffer, append] →
  (event end) PostRoll (default 10 s, extended by new events) → Idle. Max piece 60 s, then
  rotate (new file, same review item). Continuous mode = always Recording. Mixed mode:
  continuous sub-stream + event main stream (cheap long history, full quality on events).
- **Event model**: `event(camera, source, kind, start, end, data)`; consecutive events merge
  into **review items** (Frigate's idea: non-overlapping per camera, alert vs detection
  classes by kind), with thumbnail (snapshot JPEG), reviewed-by-user flag.
- **Timestamps**: 90 kHz media time from RTP, mapped to wall clock at session start with RTCP
  SR when present; detect camera clock jumps; store `start_time_90k` in Unix-epoch 90k like
  Moonfire.

### 5.3 Storage layout

```
/var/lib/rynas-surveillance/          (system volume, state)
  surv.db                              SQLite WAL: cameras, streams, sample_entries,
                                       recordings(file, start90k, dur90k, bytes, entry_id,
                                       frag_index BLOB), events, review_items, users_reviewed,
                                       retention rules
/var/cache/rynas-surveillance/         thumbnails (WebP/JPEG), export temp
<volume>/@surveillance/ (btrfs subvolume, no snapshots, compression=none)
  .rynas-surv-meta                     dir uuid + db uuid (Moonfire's meta idea)
  <camera-id>/<main|sub>/YYYY/MM/DD/HHMMSS-<recid>.mp4   (fMP4, ≤ 60 s each)
  exports/                             user exports, excluded from retention
```

Recovery: if `surv.db` is lost, rebuild by scanning the fMP4 files (init → codec, `tfdt` →
times). If a file is missing, its row becomes a gap. Startup: `readdir` presence check only;
deep check (size/parse) on demand.

### 5.4 API toward rynas-web (and so the web UI and the Android app)

All under `/api/v1/plugins/surveillance/` (rynas-web adds `x-rynas-user`; permissions per
camera: view live, view recordings, PTZ, admin).

| Method | Path | Purpose |
|---|---|---|
| GET/POST/PATCH/DELETE | `cameras`, `cameras/{id}` | CRUD, test connection, stream roles (main/sub), recording mode, pre/post roll, retention |
| POST | `discover` | WS-Discovery scan → candidates (+ ONVIF probe with credentials) |
| GET | `cameras/{id}/snapshot.jpg` | latest snapshot (camera URI or key-frame decode) |
| GET (WS) | `cameras/{id}/{stream}/live` | MSE fMP4 live: JSON hello with codec string → client picks; binary init + fragments; `drop` / `error` messages |
| POST | `cameras/{id}/{stream}/webrtc` | WHEP-style SDP offer/answer (phase 2), incl. back-channel audio |
| GET | `cameras/{id}/{stream}/live.m3u8` | LL-HLS for Media3/Safari |
| GET | `recordings?camera=&from=&to=` | coalesced runs for the timeline (+ `days=true` per-day totals) |
| GET | `cameras/{id}/{stream}/view.mp4?from=&to=` | progressive MP4 for any range, Range + ETag (download/share) |
| GET | `cameras/{id}/{stream}/vod.m3u8?from=&to=` | HLS fMP4 VOD playlist with byte-range segments (scrubbing in web and Android) |
| GET | `events?…`, `review?…`; POST `review/{id}/reviewed` | event list, review items, mark reviewed |
| POST | `events` | manual/external event (API, home automation, rynas rules) |
| GET (SSE/WS) | `events/stream` | live event push for UI and app foreground |
| POST | `cameras/{id}/ptz` | continuous move / stop / goto preset / presets CRUD |
| POST | `exports`; GET `exports/{id}` | export jobs (copy or ffmpeg transcode) |
| GET | `status` | per-stream bitrate, fps, last error, disk usage, retention forecast ("days left") |

The Android app uses the same endpoints via rynas-web with its device token; notifications
from `events/stream` (foreground) and a push channel (background) to be defined with the
rynas-apk work.

### 5.5 Phasing (suggested)

1. RTSP (retina) → fMP4 writer → continuous + event recording with ONVIF PullPoint events,
   SQLite index, retention + disk-full guard, timeline + `view.mp4` + HLS VOD, MSE live.
2. Android app (Media3), push notifications, PTZ, snapshots, vendor event adapters.
3. Motion fallback (openh264/ffmpeg pipe), masks/zones; WebRTC with two-way audio (str0m).
4. Optional detection (tract, motion-gated), storage tiers, VAAPI paths.

---

## 6. Open risks

- **retina single maintainer / pre-1.0**: mitigated by permissive license (fork possible),
  trait boundary, our own camera capture corpus for regression tests.
- **Camera ONVIF quirks** (events topics, PullPoint renew bugs, time drift, Digest vs
  WS-Security): need a lab of real cameras (Hikvision, Dahua, Reolink, TP-Link, cheap
  no-names) and a debug view of raw SOAP/event XML.
- **H.265-only cameras + browsers without HW HEVC**: rely on H.264 sub-streams; tell the user.
- **J1800 with 2 GB**: memory budget per stream must be measured; limit cameras (e.g. ≤ 4
  main + 4 sub *estimate*) and disable motion fallback by default there.
- **WebSocket through rynas-web's plugin proxy**: checked 2026-12-13 — rynas-web has no
  WebSocket support today (`crates/rynas-web/src/plugins.rs` streams plain HTTP; no
  `Upgrade` handling anywhere in `crates/rynas-web/src`). Phase 1 needs HTTP/1.1 upgrade
  pass-through in the plugin proxy (hyper `upgrade::on` on both sides, after the usual
  session/CSRF/device checks). Fallback without it: live over chunked HTTP fMP4
  (`fetch()` + ReadableStream → MSE), which the proxy already streams, but HTTP/1.1 limits
  it to ~6 tiles per host unless rynas-web serves HTTP/2.
- **openh264 patents**: compiling from source vs Cisco's binary license; document; ffmpeg
  subprocess is the alternative.
- **Clock/timezone**: store UTC 90k; cameras with wrong clocks must not shift events (use
  NAS arrival time for events, camera time only as a hint).
