# Photos plugin — Phase 1 roadmap

Date: 2026-11-30. Milestones are small and end with something testable on the DS920+ and the
QNAP. Each one closes with the rynas checklist (tests, clippy, i18n, docs) and a `.deb` from
`rbuild`. Order can change after the maintainer answers the open questions of
`04-decisions.md`.

| M | Content | Done when |
|---|---|---|
| M0 | Workspace crate `rynas-photos` (the core and UI crates split off when they get code: M1, M2), `.deb` with socket + service units and hardening, manifest, proxy in rynas-web (404 without the plugin), API types, SQLite schema + migrations, idle exit | `apt install` / `apt remove` leave rynas unchanged; with the plugin idle `systemctl status` shows no process; RSS measured |
| M1 | Libraries: rynasd grants ACLs, personal `~/Photos` per user, shared libraries marked by the admin; indexer (discover, `nom-exif` metadata, dates with zones, BLAKE3, stacks RAW+JPEG/live/burst), thumbnails + previews (zune-jpeg DCT scaling, fast_image_resize, ffmpeg for HEIC/video, `@eaDir` reuse), job queue, events from rynasd (`photos::changed`) + fanotify, rescan when awake | 53 k photo test library indexed, throughput measured on DS920+ and QNAP; disks sleep while idle |
| M2 | Web UI: timeline (justified grid, virtualized, month scrubber), viewer (zoom, swipe, video, live photo, info panel), folder view, spaces toggle, select + favorite/archive/hide/delete (recycle bin), download | smooth scroll over 53 k items on a weak laptop; first page < 100 ms end to end on LAN |
| M3 | Albums (manual, smart, from folder), rating, metadata edit (date/zone/place/description) + optional XMP write-back, search (filters + `filter:value`, FTS5), places (offline geocoding) + map (MapLibre + PMTiles) | search answers < 50 ms on 53 k; map shows clusters offline |
| M4 | Sharing: album members with roles, public links (password, expiry, download, upload, location off), exposure through web access, notifications on shares | link opened from outside via Caddy without login, no GPS in what it serves |
| M5 | Faces: detector + recognizer per D-PH-FDET/FREC (benchmarks first: tract load, speed, accuracy on a labelled sample of the maintainer's photos), quality gate, incremental clustering, people UI (name, merge, split, not this person, hide, min faces) | first pass of 53 k on the DS920+ within one night; precision/recall measured on the sample |
| M6 | **RyNAS Photos**, an Android app of its own (D-PH-APP) in the `rynas-apk` repo: Gradle modules `:common` (pairing by QR, TLS pinning, session, API client, shared with `:app`), `:app` (management, unchanged) and `:photos`; timeline (month buckets + columnar detail, thumbhash placeholders, offline cache with delta sync), viewer, share/album actions; the **photo backup moves into it** with `upload/check` BLAKE3 dedup: it takes over the settings and the already-uploaded index of the management app's backup, which then turns itself off with a notice (kept a few releases for who does not install the new app) | timeline on the phone over the 53 k library; backup skips files already on the NAS by hash; a phone moved from the old backup uploads nothing again |
| M7 | Video: posters, short hover previews, on-demand transcode for browsers that cannot play the original (VAAPI), LRU cache | iPhone HEVC plays in Firefox through the transcode |
| M8 | Migration from the previous NAS photo app (albums, people names, favorites), similar duplicates, memories ("on this day"), locked folder | home library moved with its albums and names |
| M9 | Optional heavy features: desktop helper (`ort` + CUDA), OCR, multilingual semantic search, partner sharing filtered by person/date | helper indexes 53 k in < 1 h; search "beach at sunset" in Italian works |

## Status

- **M0 done** 2026-11-30 (0.9.28, tried on the DS920+): package 494 KB, `apt install` creates
  the user and starts only the socket (service inactive); first request through socket
  activation 130 ms, then 31 ms; RSS 5.2 MB (PSS 2.4 MB, anonymous 0.6 MB); leaves after
  120 s idle and starts again on the next request; `systemd-analyze security` 0.7 SAFE;
  only root and rynas-web reach the socket; `apt remove` leaves rynasd and rynas-web running
  without a restart, the index stays until purge.
- **M1 in progress** 2026-12-01 (0.9.34, DS920+): indexer, thumbnails and previews, rynasd's
  change recorder (fanotify filesystem marks, btrfs subvolumes through a detached top-level
  mount) and catch-up when the disks are awake. A phone's 2,038 photos and videos (758 MB)
  copied into `~/Photos`: picked up 3 s after the copy, walked in 0.14 s, metadata for all,
  thumbnails and previews for all in about 100 s (about 20 files/s, 2 min 17 s of CPU),
  no errors. Deleting a folder removes its assets; idle, the plugin exits and rynasd uses
  no CPU. `apt remove` unmounts the libraries; reinstalling mounts them again and the
  index is kept (2,050 files walked again in about 1 s). On a J1800 (2 GB) a shared library
  of 13,576 items (45 GB): walked in 2 s, metadata at about 37 items/s, thumbnails and previews
  at about 1.6 JPEG/s with one job at a time (half the cores), a few hours in all at low
  priority. The 53 k library was not copied: the maintainer accepted these measurements.
- **M2 in progress** 2026-12-01: timeline with squares or real shapes, thumbhash placeholders,
  scrubber and viewer (0.9.36–0.9.42); selection with favorite, archive, download (zip) and
  delete to the recycle bin through the file manager, Favorites and Archive views (0.9.43–0.9.44);
  folder view, `GET libraries` with the user's paths, live and motion photos played in the
  viewer (0.9.45). Left for M2: smooth scroll measured over 53 k on a weak laptop.
- **M3 in progress** 2026-12-02 (0.9.52): albums (manual, smart = a saved search, from a folder:
  a live view of it), each user's own, shown as timelines; search on the timeline's rows with
  words (FTS5 on paths, cameras, lenses) and `filter:value` terms (date, type, favorite, camera,
  lens, folder, album; Italian names too), filter chips, "Save as smart album". The viewer's bar
  and arrows hide after 2.5 s without the pointer.
- 0.9.53: rating, description, date (zone, shift) and place edits shared by the library's
  readers, made by its writers, surviving new readings; XMP rating and description read from
  sidecars and JPEGs; places found offline (GeoNames cities500 in the package), the Places view
  and `place:`. Left for M3: XMP write-back (the map came with 0.9.57).

## Benchmarks to run before committing to a model (start of M5)

1. Load YOLOv5n-face, YOLOv5s-face, EdgeFace-S, AdaFace R18 in tract 0.23 (`tract … dump`).
2. Speed on DS920+ (J4125), QNAP (J1800) and Ryzen 1800X, with and without `ort`.
3. Accuracy on ~500 of the maintainer's photos with ~20 labelled people (group shots,
   children over years, profiles), against the YuNet + SFace baseline.
- **M4 in progress** 2026-12-03 (0.9.54): shared albums (viewer, contributor, editor; items
  shown while their adder reads them) and public links (password, end, downloads, location off
  by default with GPS blanked in originals). Left for M4: per-library restrictions, upload
  through links, notifications on shares.
- **M7 started, M8 started** 2026-12-03 (0.9.55): playable copies of videos the browser cannot
  play (software H.264, cached); import of albums and favorites from Synology Photos. Left:
  VAAPI, hover previews; people's names (with M5); Immich.
- 0.9.57 (2026-12-03): **map** in Places (MapLibre 6 + PMTiles, vendored and served by the NAS;
  the world extract, zoom 0–6, 45 MB, is published by the `map` workflow at the fixed release
  `map` and downloaded by rynasd when an administrator asks; clusters, the photos in view below,
  the viewer on a click). **VAAPI** for the video copies, as the best media servers do it: on
  by default when the render node opens, decode+scale+encode on the GPU (`scale_vaapi`,
  `h264_vaapi`), software decode + GPU encode for turned or HDR videos and codecs the GPU
  cannot decode, the processor last; a step that failed for a codec is skipped until the next
  start; `--video-hardware off`. The unit opens only the DRM nodes (`DevicePolicy=closed`,
  `DeviceAllow=char-drm rw`, the user in `render`); MemoryDenyWriteExecute holds with iHD and
  i965. Measured under the unit's sandbox: DS920+ (J4125, iHD) 10 s of 1080p in 3 s on the GPU
  against 8 s in software; QNAP (J1800, i965) encode on the GPU, HEVC decode in software.
- **M5 started** (0.9.57): **faces** with YuNet 2023mar (detection, MIT) and SFace 2021dec
  (recognition, Apache-2.0) from OpenCV Zoo, run in process by tract 0.23 (pure Rust, no JIT);
  the models (39 MB) published by the `faces` workflow at the release `faces`, downloaded by rynasd
  when an administrator turns faces on. Measured on 248 labelled faces of 18 people of the
  maintainer's Synology Photos (read only): 225 found (91%); same person median similarity
  0.55, other people 99th percentile 0.30; greedy grouping at 0.40: 15 groups for 14 people
  with 3+ faces, 100% pure, 93% of the faces grouped; 192 ms per picture (preview, all its
  faces) on one Ryzen 1800X core. People are groups of faces shared by the NAS; each user names
  or hides them for themselves; `person:` in search; "Same person" merges.
- 0.9.59 (2026-12-03): **faces in the viewer** (boxes over the photo while the info panel is
  open, a row per face with the person's name, typed there too) and **faces placed by hand**
  (`PATCH face/{id}`: to a named person, a new person, or "not this person"; the grouping
  leaves them, migration 17 `face.manual`); face pictures cut outside the index lock and the
  daemon's blocking threads capped at 8 (a People page asking for all its faces ran the unit
  out of tasks: the JPEG decoder's threads failed with EAGAIN). Left: the heavier models of
  the benchmark list.
- 0.9.60 (2026-12-03): **Trash** (photos deleted from Photos recorded before they go to the
  shared folder's recycle bin; the page finds their files there by size and date, `Copy #n of`
  included, puts them back with a move of the file manager or deletes them for good; once
  indexed again they get their albums, marks and edits back; thumbnails kept meanwhile).
  **Hover previews** (M7: three silent seconds at 480 px, made on the first request through the
  copies' GPU steps, one at a time, others answered busy, kept up to 512 MB; DS920+: 0.6-2 s
  the first time on the GPU, 85-280 KB). **XMP write-back** (M3: rating, description, date,
  place into `<name>.xmp`, or into the editor's sidecar, where only what was edited here is
  replaced; written by the
  page through the file manager as the user; Undo edits takes Photos' sidecar to the bin).
  **Names from Synology Photos** (M8: each named person goes to the person whose faces are in
  most of their photos). A person needs three pictures, not three faces.
