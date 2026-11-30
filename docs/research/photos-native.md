# Research: a native photo library (faces, places, search, sharing, spaces)

Date: 2026-11-30. Feeds `../photos/` (D-PH-*). Sources were read on that date; values marked
*(unverified)* came from memory or secondary sources and must be checked before they drive
a decision. Product names appear here only (research), never in UI, code or commits.

## 1. Feature survey

| Area | What the reference products do | Take |
|---|---|---|
| Management | Immich: timeline, "recently added", archive, favorites, rating, 30-day trash, PIN locked folder, stacks, duplicate resolution, memories, nightly integrity check. PhotoPrism: forced RAW+JPEG and live stacks, optional stacking by sequence/time/ID; "private" flag. | timeline + folders, favorite, rating, archive flag, trash through the rynas recycle bin, RAW+JPEG/live/burst stacks, exact duplicates; later locked folder, similar duplicates, memories |
| Metadata | Immich writes XMP sidecars (`IMG.jpg.xmp`), merges, **fails silently on read-only mounts**; album data of external libraries is lost when files move. | DB first, optional async XMP write-back per library with a visible error when it cannot write |
| Albums | Immich: manual albums, viewer/editor, no smart albums (workflows instead). Synology: conditional albums; with shared-space sources they need full access and **are deleted when access shrinks**. | manual + smart albums (saved search) + "album from folder" view; a smart album over several libraries shows only what the viewer may read, never deleted on permission changes |
| People | Immich: name, merge, hide, cover, birthday, min faces (3), per user; "cluster groups" (v3.2) needed a re-run that lost names; person sharing (v3.3). Synology: name, hide, merge, manual assign. | people **per library** (personal private, shared common), "not this person", min faces, hide, merge; later aliases per user, birthdays, pets |
| Places | Immich: offline GeoNames geocoding; MapLibre with vector tiles from its own service, custom style URL. OSM tile policy forbids offline/bulk use. PMTiles: one file, HTTP range reads, planet ≈ 120 GB, z0–6 ≈ 60 MB. | GeoNames cities500 + admin1/2 in SQLite; MapLibre + local low-zoom PMTiles by default, optional regional extract or external style URL; location stripped from public links by default |
| Search | Immich: CLIP/SigLIP2, filters, OCR, AND/OR v2. PhotoPrism: `filter:value` syntax. Synology: quick filters on EXIF, "subjects". | filter chips + `filter:value` syntax on FTS5 now; OCR and semantic search later, optional |
| Sharing | Immich: album roles, partner sharing (whole library), links with expiry/password/upload/slug. Synology: viewer/downloader/provider, "photo request" links. Ente: collaborator/viewer, device limit, allow uploads. | album roles viewer/contributor/editor; links with password, expiry, download, upload, location on/off (off), EXIF on/off; later filtered partner sharing and request links |
| Spaces | Synology: Personal Space = `homes/<u>/Photos`; Shared Space = `/photo` share, Photos' own permissions (viewer/downloader/uploader/manager) separate from the share ACLs. Immich: one owner per library, **no shared space** (long-standing request; only a fork has it). Ente: no shared space. | personal = `~/Photos`, shared = shares marked as photo libraries, rights = the share's rights in rynas (one permission model, not two) |
| Mobile API | Immich: `timeline/buckets` (month counts) + `timeline/bucket` columnar arrays (`id[]`, `ratio[]`, `thumbhash[]`, …), delta sync since v3.0. | same shape: month buckets + columnar detail with aspect ratio and thumbhash; cursor `(updated_at, id)` delta sync for an offline cache |

Sources: Immich docs ([sharing](https://docs.immich.app/features/sharing),
[XMP](https://docs.immich.app/features/xmp-sidecars), [libraries](https://docs.immich.app/features/libraries),
[faces](https://docs.immich.app/features/facial-recognition), [search](https://docs.immich.app/features/searching),
[locked folder](https://docs.immich.app/features/locked-folder),
[geocoding](https://docs.immich.app/features/reverse-geocoding), [map styles](https://docs.immich.app/guides/custom-map-styles),
[time bucket DTO](https://raw.githubusercontent.com/immich-app/immich/main/server/src/dtos/time-bucket.dto.ts)),
Synology ([DSM 7.3 spec](https://www.synology.com/en-global/dsm/7.3/software_spec/synology_photos),
[shared space permissions](https://kb.synology.com/en-me/DSM/tutorial/How_do_I_set_access_permissions_for_Synology_Photos_Shared_Space)),
PhotoPrism ([stacks](https://docs.photoprism.app/user-guide/organize/stacks/),
[filters](https://docs.photoprism.app/user-guide/search/filters/)),
Ente ([sharing](https://ente.com/help/photos/features/sharing-and-collaboration/share)),
[OSM tile policy](https://operations.osmfoundation.org/policies/tiles/), [Protomaps](https://docs.protomaps.com/guide/getting-started).
The Synology help pages render without text to a fetcher: the separation of Photos
permissions from share ACLs is *(unverified)*.

## 2. Faces

### Licenses (checked 2026-11-30)
- InsightFace (SCRFD, buffalo_l, antelopev2, model-zoo ArcFace): code MIT, **weights
  non-commercial research only** (README, 2025-11-24 update adds a purchase address). Excluded.
- LVFace: weights non-commercial; TopoFR: no weight license found. Excluded.
- Common residual risk: WIDER FACE, MS1M, WebFace are research-licensed datasets; it affects
  every public model including YuNet and SFace. Mitigation: download weights on first use
  instead of embedding them (D-PH-MODELS).

### Detectors (WIDER FACE val AP easy/medium/hard, 640 px)

| Model | AP | GFLOPs | License (code / weights) |
|---|---|---|---|
| YuNet 2023mar | 88.4 / 86.6 / 75.0 | ~0.3 | MIT / MIT; a 2026may release with dynamic input exists *(unverified)* |
| YOLOv5n-0.5-face | 90.8 / 88.1 / 73.8 | 0.57 | GPL-3.0 |
| **YOLOv5n-face** | 93.7 / 91.5 / 80.3 | 2.1 | GPL-3.0 (compatible with AGPL-3.0, GPLv3 §13) |
| YOLOv5s-face | 94.7 / 92.8 / 83.0 | 5.75 | GPL-3.0 |
| YOLOv8n-face | 93.8 / 91.8 / 79.4 | 8.1 | repo says MIT, derived from AGPL code |
| SCRFD 2.5G / 10G | ~78 / ~83 hard *(unverified)* | 2.5 / 10 | weights non-commercial |
| RetinaFace-MNet0.25 | ~73.8 hard *(unverified)* | ~1 | MIT |
| BlazeFace | — | <0.1 | Apache-2.0; close-up faces only |

Repos: [YuNet](https://github.com/opencv/opencv_zoo/tree/main/models/face_detection_yunet),
[YOLOv5-face](https://github.com/deepcam-cn/yolov5-face), [YOLOv8-face](https://github.com/lindevs/yolov8-face).

### Recognizers

| Model | LFW / CFP-FP / AgeDB | IJB-C TAR@1e-4 | Cost | Dim | Weights license |
|---|---|---|---|---|---|
| SFace (ryface today) | ~99.6 | not reported | ~0.5 GFLOPs | 128 | Apache-2.0 |
| **EdgeFace-S γ0.5** | 99.78 / 95.74 / 97.03 | ~95.6 *(unverified)* | 306 MFLOPs, 3.65 M | 512 | **conflict**: GitHub BSD-3 vs model card CC BY-NC-SA |
| EdgeFace-XS γ0.6 | 99.73 / 94.71 / 96.08 | — | 154 MFLOPs | 512 | same conflict |
| **AdaFace R18 / R50 / R100** | — | R50 96.98, R100 97.66 | ~2.6 / 6.3 / 24 GFLOPs | 512 | MIT |
| AuraFace R100 | 99.65 / 95.19 / 96.10 | — | ~24 GFLOPs | 512 | Apache-2.0, commercial data; weak for its cost |
| ArcFace R100 | ~99.8 / 98 / 98 | ~97 | 24 GFLOPs | 512 | non-commercial |

Repos: [EdgeFace](https://github.com/otroshi/edgeface) ([LICENSE](https://raw.githubusercontent.com/otroshi/edgeface/main/LICENSE),
[model card](https://huggingface.co/Idiap/EdgeFace-XXS)), [AdaFace](https://github.com/mk-minchul/AdaFace),
[AuraFace](https://huggingface.co/fal/AuraFace-v1).

What others ship: Immich buffalo_l/antelopev2 (non-commercial) + DBSCAN-like incremental
clustering, min 3 faces; PhotoPrism YuNet + SFace, faces ≥ 112 px and score ≥ 85 to seed,
core of 5, core distance 0.72, attach distance 0.25 with a margin over the second candidate
([doc](https://docs.photoprism.app/user-guide/ai/face-recognition/)); LibrePhotos SCRFD +
ArcFace + HDBSCAN; Ente YOLO5Face-s + MobileFaceNet with blur/pose-aware incremental
clustering ([ml](https://ente.com/ml/)).

### Runtime
- tract 0.23: YOLOv5-face uses plain ops (Conv, Sigmoid, Resize nearest, Slice…); AdaFace is
  an IR-ResNet (PReLU, BN); EdgeFace needs LayerNorm, GELU, MatMul, Softmax — to verify with
  `tract … dump`. int8 (QLinearConv) in tract: experimental.
- candle / burn: partial ONNX import, no better x86 kernels without AVX2. No gain.
- `ort` (onnxruntime): ~20 MB native library, runtime kernel dispatch works without AVX2,
  ~1.5–2.5× faster on CPU *(estimate)*, and the only practical way to CUDA (desktop helper)
  or OpenVINO (J4125 iGPU). Optional feature, not the default.

### Clustering
1. Quality gate: face side ≥ 40 px to embed, ≥ 80–112 px to seed a cluster, detector score
   ≥ 0.7, Laplacian variance for blur, yaw from the 5 landmarks (drop > ~45°).
2. Two passes: good faces form clusters (incremental DBSCAN, core 3, cosine ≈ 0.4–0.5 to
   tune per model; or Chinese Whispers on a k-NN graph, k = 10–20); the rest attach to the
   nearest cluster only with a margin over the second candidate.
3. Several centroids per person (children grow up); user actions are hard constraints.
4. Scale: 80 k × 512 × f16 ≈ 80 MB; one brute-force query ≈ 41 MFLOP (ms); a full re-cluster
   ≈ 5 min on a J4125. Brute force with SIMD up to ~300 k faces; beyond, `hnsw_rs` or
   `instant-distance` (pure Rust).

### Speed estimate for 53 000 photos (to measure in M5)
Calibration: SFace 41 ms on a Ryzen 1800X → tract ≈ 10 GFLOP/s per Zen 1 core; Goldmont Plus
without AVX/FMA ≈ 3 GFLOP/s per core, 10–12 GFLOP/s on 4 cores. YOLOv5n-face at ~640×480
≈ 0.15 s/photo + EdgeFace-S ≈ 0.05 s/face × 1.5 faces → ~0.25–0.3 s/photo → **4–5 h** on a
J4125 (2–3 h with YOLOv5n-0.5 or `ort`), 15–20 h on a J1800, 15–30 min on an RTX 4070 where
decoding becomes the limit.

### Relevance for ryface
ryface does 1:1 login on close frontal IR frames: small-face detection does not matter.
Candidates worth a later test there: YuNet 2026may (dynamic input, removes the fixed-shape
workaround) and EdgeFace-S (better than SFace at lower cost) if its weight license is
confirmed and it holds up on IR. Decision deferred to the maintainer after the photo
plugin's tests.

## 3. Indexing rules of other libraries (2026-11-30, for M1)

Read from current sources and docs (Immich `server/src/services/metadata.service.ts`,
`library.service.ts`, `repositories/metadata.repository.ts` and `asset.repository.ts`; the
exiftool-vendored `Timezones.ts`; PhotoPrism `internal/meta/resolver.go`, `exif.go`,
`pkg/txt/datetime.go`, `pkg/fs/filepath.go`, `internal/photoprism/mediafile.go`; Ente
`web/packages/gallery/services/upload/date.ts`, `upload-service.ts`; digiKam
`metaengine_item.cpp`, `dimgloader.cpp`; Google's Motion Photo format 1.0; ExifTool's Apple and
QuickTime tag tables; Synology's similar-photos post).

| Topic | What others do | rynas (M1a) |
|---|---|---|
| Capture date | Immich: SubSec/DateTimeOriginal → CreateDate → MediaCreateDate → GPSDateTime…, no file-name date, fallback min(mtime, birthtime). PhotoPrism: metadata (year > 1000) → path → metadata modify date → mtime, with a source label. Ente and PhotoPrism read dates from file names (camera, WhatsApp, Screenshot, signal), plausible years only | DateTimeOriginal (+ OffsetTimeOriginal) → CreateDate → GPS time → file name (1990 to tomorrow) → EXIF ModifyDate → mtime; source stored (`taken_src`) |
| Time zone | exiftool-vendored: offset tags (not plain OffsetTime) → GPS position → GPS time difference → videos as UTC; PhotoPrism puts GPS position first (wrong near borders) | offset tag → GPS time difference (15-minute steps) → unknown (wall clock kept). Zone from the GPS position: M3, from the offline GeoNames table (it has a zone per place) |
| File-name quirks | Pixel `PXL_` names are UTC; WhatsApp names carry a date only | `PXL_` read as UTC; a date-only name takes the file's time when it falls on that day |
| Live photos | Immich pairs by Apple ContentIdentifier only and hides the video; PhotoPrism by same name in the folder; Ente by base name, both ≤ 20 MiB, dates within a day. Samsung/Google motion photos: video embedded (XMP MotionPhoto/MicroVideo, Container directory), the flag alone is not proof | same base name in the folder and within a day; video hidden behind the photo. ContentIdentifier and embedded motion videos: with the maker notes / video milestone |
| Stacks | PhotoPrism: same name always (RAW+JPEG, live); sequence, unique ID and place-and-time stacks optional and off by default. Immich: manual stacks only (burst ids stored, not used). Synology: perceptual "similar" grouping within ±12 h | RAW+JPEG, live, Apple edits (`IMG_E…`), Pixel variants, named bursts (`_BURST…`, `YYYYMMDD_HHMMSS_NNN`); no stack from sequence or time alone |
| Rescans and moves | Immich: mtime only, path identity, moved files become new assets, missing files offline then trash after 30 days. PhotoPrism: size + mtime; unknown path looked up by whole-file SHA-1 (rename if the old path is gone) | (dev, inode, size, mtime); a new path with the inode, size and time of a missing one is a rename (identity kept); missing files deleted after a complete walk (no user data yet: "offline with a grace period" when albums and favorites exist) |
| Exclusions | Immich: `@eaDir`, `._*`, `#recycle`, `#snapshot`, `.stversions`, `.stfolder`, hidden; PhotoPrism: names starting with `.`, `@`, `_.`, `__`, `.ppignore` | hidden names, every `@…`, `#snapshot`, `#recycle`, `lost+found`; links never followed, one file system |
| Hash | Immich and PhotoPrism: SHA-1 of the whole file (Immich external libraries: of the path); digiKam: partial MD5 (collisions on TIFF) | BLAKE3 of the whole file, after the metadata |
| HEIF layout | Phones (a Galaxy S25 seen on the DS920+) write the image data (`mdat`, megabytes) before `meta`; a reader that stops at `mdat` finds no EXIF | `meta` found by walking the top-level boxes; the `Exif` item located through `iinf`/`iloc` and read as TIFF (`rynas-photos::heif`); files read before are read again (schema 3) |
| Easy to miss | GPS 0,0 is "no GPS"; HEIF rotation instead of EXIF Orientation; dates of 0000/1970 and in the future; leftover motion-photo flags | 0,0 and out-of-range GPS dropped; dates before 1990 dropped; HEIF rotation with the thumbnails (M1b) |
