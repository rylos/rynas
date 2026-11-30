# Photos plugin — Phase 0: context and constraints

Date: 2026-11-30. Status: design draft, no code. Internal name: `rynas-photos`
(working name in the maintainer's notes: "ryphoto"). The UI calls it **Photos**.

## Why (revision of D-PHOTOS)

D-PHOTOS (2026-11-05) chose a catalogue app and no own photo module; the wiring is in
`../phase2/photos.md`. On 2026-11-30 the maintainer chose to add a **native, optional photo
plugin**. The catalogue app stays: whoever prefers it installs it and never installs this
plugin. The reasons that tipped the choice:

- **Team shared space.** The small-office case (customer photos on a share, seen by a team)
  has no native answer in the catalogue app (`../research/photos-nvr.md`, "Gap to declare").
- **Small hardware.** The test NAS have 4 GB (J4125) and 2 GB (J1800). A database server, a
  cache server and a machine-learning service do not fit next to Samba, Docker and the rest.
- **Disks that sleep.** rynas works by events and lets disks spin down. A photo library
  should be browsable (timeline, thumbnails, people, map) without waking the HDDs: only
  opening an original does.
- **One identity and one permission model.** rynas users, shares and ACLs, devices paired
  with the app, notifications and tasks: no second account system, no read-only mounts to
  wire, no API key to keep.

## Constraints set by the maintainer

| Topic | Constraint |
|---|---|
| Language | pure Rust wherever a mature crate exists; external tools only where Rust has none (see D-PH-DECODE) |
| Speed | "ultra fast": opt-level 3, timeline first page in milliseconds, smooth over 100 000+ items on a J4125 |
| Optional | a separate `.deb` (`rynas-photos`), installed from "Apps & Plugins". **Not installed = zero RAM, zero CPU, no screen, no menu entry**. Installed and idle = no resident process (socket activation, exit when idle) |
| Coexistence | the catalogue app and its wiring (`../phase2/photos.md`) keep working, with or without the plugin |
| Spaces | **personal space** = the user's home folder `Photos` (where the RyNAS app's backup writes, `Photos/YYYY/MM`); **shared space** = shares an administrator marks as photo libraries, with their permissions |
| Faces | face detection and recognition, reusing ryface (`ryface-vision`, `ryface-models`) |
| Features | the common feature set of the reference photo managers (research in `../research/photos-native.md`) |
| Ingest | the RyNAS app backup stays the single phone ingest; the plugin indexes what lands in the folders |
| Rest | no polling, no periodic disk work; event driven, disks must be able to spin down |
| Generic first | plain Debian 13; nothing depends on Synology hardware (a migrated volume's `@eaDir` thumbnails are a bonus, read when present) |
| Neutral product | no other product named in UI, code or commits; research documents may name them |
| Language | code, docs and UI in American English; translations through `assets/i18n` |
| Process | phase 0 (these documents), then phase 1 by milestones (`02-roadmap.md`); build on `rbuild`, release by tag; push only with the maintainer's ok |

## Starting material

- **rynas** (`../phase0/`): two processes (rynas-web unprivileged, rynasd root), plugins as
  separate socket-activated processes in their own `.deb` (`../phase0/01-architecture.md`,
  "Plugin system"), files worker that runs as the requesting user, thumbnails per user with
  ffmpeg (`rynas-files::thumbs`), EXIF with `nom-exif` (`rynas-files::media`), resumable
  uploads, paired devices with bearer tokens, `photos::uploaded` batching after uploads.
- **ryface** (MIT OR Apache-2.0, `~/dev/ryface`): YuNet 2023mar detection with 5 landmarks,
  Umeyama alignment to 112×112, SFace 128-d embedding, cosine; tract-onnx 0.23, CPU only,
  models embedded (≈ 39 MB). 17 ms detection + 41 ms per face on a Ryzen 1800X (small IR
  frames, not measured on photos). No clustering, thresholds tuned for 1:1 login.
- **RyNAS Android** (`rynas-apk`): backup through the files API (16 MiB chunks, resume, skip by
  name + size + mtime, no hash), Coil + zoomable viewer, ExoPlayer, authenticated thumbnails.
  A timeline screen needs a cursor-paged list and thumbnail URLs with the same bearer auth.
- **Real library**: ~53 000 photos on the maintainer's home NAS, today in Synology Photos,
  with `@eaDir` thumbnails and albums/people that a migration should keep.

## Hardware targets

| Machine | CPU | RAM | Notes |
|---|---|---|---|
| DS920+ (synodeb) | Celeron J4125, 4c, no AVX2 (`x86-64-v2`) | 4 GB | iGPU i915, VAAPI `/dev/dri/renderD128` |
| QNAP HS-251 | Celeron J1800, 2c | 2 GB | the floor: must stay usable, faces may be slow |
| DS923+ (home, after migration) | Ryzen R1600 | 4–32 GB | the real 53k library |
| pc-casa (optional helper) | — | — | RTX 4070, could take heavy first indexing (D-PH-REMOTE) |

## Out of scope for phase 1

Photo editing beyond rotate/crop-free metadata edits, RAW development, printing, a desktop
sync client, a second phone ingest path, video streaming with adaptive bitrate.
