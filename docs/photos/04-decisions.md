# Photos plugin — Phase 0 decisions

Status: **proposed** = recommendation waiting for the maintainer; **taken** = chosen by the
maintainer. Every row was reviewed with the maintainer on 2026-11-30 and taken as recommended
(those asked one by one: PROC, CACHE, WATCH, DECODE, THUMB, STACK, TIMELINE, INGEST, UI, TRASH,
META, ALBUM/ROLES, LINK, PEOPLE, MAP; the rest accepted together); a row is asked again only if
a milestone shows it needs changing. Research behind each row: `../research/photos-native.md`.

## Foundation

| ID | Topic | Options | Recommendation | Status |
|---|---|---|---|---|
| D-PH-WHY | Own module or catalogue app | own module · catalogue app only | native optional plugin; the catalogue app stays | **taken** 2026-11-30 |
| D-PH-REPO | Where the code lives | crates in the rynas workspace · separate repo | crates in rynas (`rynas-photos`, `rynas-photos-core`, `rynas-photos-ui`), docs in `docs/photos/` | **taken** 2026-11-30 |
| D-PH-PKG | Footprint | built into the core · optional `.deb` plugin | optional `.deb`, socket-activated, exits when idle; not installed = 0 RAM; installed and idle = no process | **taken** 2026-11-30 ("se non lo si vuole non deve pesare in RAM") |
| D-PH-PROC | Process and identity | inside rynasd (root) · own daemon as root · own daemon as `rynas-photos` with read ACLs | own daemon as `rynas-photos`, read-only ACLs granted by rynasd, `openat2` beneath the library root; writes to originals only through the files worker as the user | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-DB | Index store | SQLite · embedded PostgreSQL · redb/sled | SQLite WAL (rusqlite, as the rest of rynas), FTS5 for text | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-CACHE | Where thumbnails and index live | next to the photos (HDD) · system disk / SSD pool | system disk or SSD pool chosen at setup with a size estimate; HDDs woken only for originals and new files | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-THUMB | Thumbnail format | JPEG · WebP · AVIF | JPEG (fastest pure-Rust encode and browser decode on weak clients); thumbhash per item for placeholders; revisit AVIF later | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-DECODE | Decoders | pure Rust only · Rust + ffmpeg · Rust + libheif/libvips | pure Rust for JPEG (jpeg-decoder with DCT scaling), PNG/WebP/GIF/TIFF (`image`) and embedded RAW previews; libheif's `heif-dec` (Debian `libheif-examples`, recommended) to a full-size JPEG in the private /tmp for HEIC/HEIF/AVIF (0.5 s for 12 MP on a J4125; `heif-thumbnailer`, a separate package, writes PNG: 1.9 s) — revised 2026-11-30 in M1b: Debian 13's ffmpeg 7.1 decodes one 512 px tile of a phone's tiled HEIC and ignores `irot`/`imir` (stitching arrives with ffmpeg 8.1); ffmpeg for video posters, tone mapped for PQ/HLG | **taken** 2026-11-30 (revised in M1b) |
| D-PH-WATCH | How changes are found | periodic scan · inotify on the trees · rynasd events + fanotify + rescan only when awake | rynasd events (files API, uploads) + fanotify watcher for SMB/NFS writes + rescan on request or when the volume is already awake; btrfs generation search to make it cheap | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-UI | How the UI ships | declarative pages · Web Component (JS) · own Leptos wasm bundle | own Leptos wasm bundle inside the plugin package, loaded by the shell only when installed (no weight in the core 2500 KiB budget); hosted as a Web Component | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-REMOTE | Heavy first indexing | NAS only · optional desktop helper | NAS alone by default; optional `rynas-photos-helper` on a desktop (previews only, device token, `ort` with CUDA) | **taken** 2026-11-30 (review with the maintainer) |
## Spaces and permissions

| ID | Topic | Options | Recommendation | Status |
|---|---|---|---|---|
| D-PH-SPACE | Model | A per-user libraries only · B personal + one shared folder · C personal + any number of shares marked as photo libraries | **C**: personal = `~/Photos` (where the app's backup writes); shared = shares an admin marks as photo libraries; enabled per user/group | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-PERM | Rights in the shared space | own photo permissions (viewer/downloader/uploader/manager) · the share's rights only · the share's rights + restrictions | the share's rights (read = view + download, write = upload/edit/delete), plus per-library restrictions an admin can only **remove** rights with (view without download, no public links, no upload from links): one model that never drifts | **taken** 2026-11-30 |
| D-PH-TIMELINE | What a user sees | separate pages per space · one timeline with source toggles | one timeline with toggles "Mine / Shared / (later) Partners", plus a page per library and a folder view | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-INGEST | Where phone photos land | personal only · choosable | personal (`~/Photos/YYYY/MM`, unchanged app); "Move to shared library" is an explicit action through the files worker | **taken** 2026-11-30 (review with the maintainer) |
## Features

| ID | Topic | Options | Recommendation | Status |
|---|---|---|---|---|
| D-PH-META | Metadata edits | DB only · XMP sidecar · DB + optional async XMP | DB + optional XMP write-back per library (`IMG.jpg.xmp`, merged), with a visible error on read-only folders | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-TURN | Turning a photo | Rewrite the file (lossless JPEG) · EXIF/XMP orientation · index only | Index only (`asset.turn`, quarter turns over the file's orientation, every picture of a stack, videos never): renditions turned once from the cached upright ones and kept beside them, sizes, thumbhash and face boxes turned on output, the original (zoom) and a live photo's clip turned in the browser; Reset undoes it; downloads stay the original file | **taken** 2026-12-09 |
| D-PH-TRASH | Delete | own trash in the DB · rynas recycle bin | rynas recycle bin of the share/home (`#recycle`), shown in Photos as "Trash" with restore; 30 days default | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-STACK | Stacks | none · RAW+JPEG + live only · + bursts/sequences | RAW+JPEG, live/motion photos and bursts (same base name / content ID / sequence) automatic; manual stack/unstack | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-DUP | Duplicates | exact (hash) · + similar (perceptual / embedding) | exact by BLAKE3 in M1; similar later with the search embedding | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-ALBUM | Albums | manual only · manual + smart (saved search) · + album from folder | manual + smart albums (a saved search, never deleted when rights change; shows only what the viewer may read) + "album from folder" as a live view; nested albums later | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-ROLES | Album sharing roles | viewer/editor · viewer/contributor/editor | viewer (see, download if allowed) / contributor (add own photos) / editor (also remove, rename, cover) | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-LINK | Public links | none · basic · full | password, expiry, allow download, allow upload, **show location off by default** (no GPS in API, GPS stripped from downloaded originals), show EXIF; exposed through the rynas web access (D-EXPOSE) | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-PARTNER | Whole-library sharing | none · partner sharing · filtered partner sharing | later: partner sharing filtered by person or date, read-only | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-PEOPLE | Scope of people | per user · per library · global with aliases | **per library**: personal people private to the owner, shared library people common to who sees it; per-user alias later | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-PEOPLEUX | People actions | — | name, merge, split, "not this person", hide, cover, min faces to show (3), birthday later; manual actions are constraints the clustering never overrides | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-GEO | Reverse geocoding | online service · offline GeoNames | offline GeoNames cities500 + admin1/admin2 in SQLite, k-d tree, no network | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-MAP | Map tiles | public OSM tiles · local PMTiles · external style URL | MapLibre + local low-zoom world PMTiles (~60 MB, part of the package or first-use download); optional regional extract; optional external style URL. Public OSM tiles excluded (tile policy) | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-SEARCH | Search | metadata filters · + text syntax · + OCR · + semantic | M3: filter chips + `filter:value` syntax on FTS5 (date, place, person, album, camera, lens, type, rating, favorite); later, optional: OCR and multilingual semantic search (SigLIP-class) on the lazy worker / helper | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-UPLOAD | App upload dedup | keep name+size+mtime · add BLAKE3 check | keep the files API upload; add `upload/check` with BLAKE3 so the app skips files already anywhere in the user's libraries | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-APP | Phone app | Photos tab in the RyNAS app · separate Photos app | separate **RyNAS Photos** app in the `rynas-apk` repo (common Gradle module for pairing, TLS, session and API client); the camera roll backup moves from the management app into it, taking over its settings and uploaded index; the management app keeps file transfers; native Kotlin like `rynas-apk`, built to be extremely fast, with the best features of the 2026 photo clients (researched at the start of M6, with the rynas-apk session) | **taken** 2026-12-01 (maintainer) |
| D-PH-MIGRATE | Existing libraries | none · import albums/people/names from the previous NAS photo app | later milestone: read the old app's database read-only (albums, people names, favorites) and its `@eaDir` thumbnails | **taken** 2026-11-30 (review with the maintainer) |
## Faces

| ID | Topic | Options | Recommendation | Status |
|---|---|---|---|---|
| D-PH-FDET | Detector | YuNet (MIT, 75.0 hard, 0.3 GFLOPs) · YOLOv5n-face (GPL-3.0, 80.3 hard, 2.1 GFLOPs) · YOLOv5s-face (83.0, 5.75 GFLOPs) · SCRFD (non-commercial) | by profile (D-PH-WEAK): **light** = YuNet on every photo + YOLOv5n-face second pass only where YuNet found small or low-score faces; **standard** = YOLOv5n-face on every photo; **quality** (helper) = YOLOv5s-face. GPL-3.0 weights accepted (rynas is AGPL) | **taken** 2026-11-30 |
| D-PH-FREC | Recognizer | SFace (Apache, 128-d) · EdgeFace-XS (154 MFLOPs, 512-d) · EdgeFace-S (306 MFLOPs) · AdaFace R18 (MIT, ~2.6 GFLOPs) | **EdgeFace-XS γ0.6**, the fastest: one recognizer for every profile, so changing profile never re-embeds. Weight license conflicting (GitHub BSD-3, model card CC BY-NC-SA): not shipped in the package, downloaded on first use with pinned SHA-256 (D-PH-MODELS). Fallback if ever needed: SFace (Apache) | **taken** 2026-11-30 (maintainer: "the fastest, nothing else") |
| D-PH-FCLUST | Clustering | DBSCAN incremental · Chinese Whispers · HDBSCAN | quality gate + incremental DBSCAN (core 3) with second-candidate margin, several centroids per person; brute-force SIMD f16 in RAM, HNSW only beyond ~300 k faces | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-WEAK | Faces on weak NAS (J1800, 2 GB) | off · light models · night window · two passes · desktop helper | faces **off by default below 3 GB RAM**, but must work there. All four combined: (1) **automatic profile** from RAM and CPU (light under 3 GB or without SSE4.2-class speed, standard elsewhere; the admin can override); (2) **night window** for face jobs (default 01:00–06:00, low priority, resumes the next night); (3) **two passes** in the light profile (D-PH-FDET); (4) **desktop helper** for the first pass, then only new photos on the NAS. Target: light profile < 150 MB RSS, 53 k photos in ~3–5 h of CPU on a J1800 (estimate, to measure) | **taken** 2026-11-30 |
| D-PH-RUNTIME | Inference runtime | tract · candle/burn · ort | tract (pure Rust) default; `ort` as an optional build feature for the helper (CUDA) and maybe OpenVINO on the iGPU | **taken** 2026-11-30 (review with the maintainer) |
| D-PH-MODELS | Model delivery | embedded in the binary · downloaded on first use, pinned SHA-256 | downloaded on first use with pinned SHA-256 into `/var/lib/rynas-photos/models` (smaller package, dataset-license risk kept away from the binary); air-gapped install by file | **taken** 2026-11-30 (required by D-PH-FREC) |
| D-PH-RYFACE | Share code with ryface | depend on ryface crates · own copy · common crate later | start from `ryface-vision` (alignment, cosine, tract plumbing) as a git dependency; models chosen here; ryface may adopt them later (maintainer decides after M5) | **taken** 2026-11-30 (review with the maintainer) |
## Open questions for the maintainer

None open. Answered 2026-11-30: GPL-3.0 detector weights accepted; EdgeFace-XS without asking
the model's authors; share rights + restrictions; faces off below 3 GB with the four strategies
of D-PH-WEAK; name in the UI "Photos"; every proposed row taken as recommended.
