# Photos plugin — Phase 0: architecture

Date: 2026-11-30. Status: design draft. Decisions referenced as D-PH-* are in
`04-decisions.md`.

## 1. Packaging and footprint (D-PH-PKG)

```
rynas (core .deb)                         rynas-photos (.deb, optional)
├── rynas-web   ── /api/v1/plugins/ ──┐    ├── /usr/libexec/rynas/rynas-photosd
│   (proxy only when the plugin is    │    ├── /usr/share/rynas/plugins/photos/manifest.toml
│    installed; 404 otherwise)        │    ├── /usr/share/rynas/plugins/photos/ui/  (wasm + js)
└── rynasd                            │    ├── rynas-photosd.socket / .service
    grants read ACLs, keeps the       └──▶ └── models: downloaded on first use (D-PH-MODELS)
    library list, fires file events
```

- A plugin in the sense of `../phase0/01-architecture.md` ("Plugin system"): own process, own
  `.deb`, socket-activated (`rynas-photosd.socket`, `/run/rynas/plugins/photos.sock`), listed in
  "Apps & Plugins".
- **Not installed**: no binary, no unit, no menu entry; the core only carries the few lines
  of proxy and file-event hook, inert without the socket (cost: bytes, not RAM).
- **Installed, idle**: no resident process. systemd starts `rynas-photosd` on the first API
  call or file event; it exits after `idle_exit` (default 120 s) with an empty queue.
  Leaving, it puts the journal into the index and joins the index's pieces on btrfs, so the
  next start reads it from a hard disk in one go; the start's upkeep runs on the index thread
  and the first request does not wait for it.
  The face and search models are loaded lazily by the worker that needs them and dropped
  with it.
- **Installed, working**: a hard memory ceiling from systemd (`MemoryHigh=`/`MemoryMax=`,
  default 384 MiB / 768 MiB on 4 GB, half on 2 GB), `CPUWeight=20`, `IOWeight=20`,
  `Nice=10`: Samba and the UI always win.
- Uninstall (`apt remove`): units, binary and UI go; the index and cache stay until purge
  (`apt purge` or "Delete library data" in the UI).
- **The plugin contract** (built in M0, `rynas_api_types::plugins`, `rynas_web::plugins`):
  rynas-web lists `/usr/share/rynas/plugins/<id>/manifest.toml` (`GET /api/v1/plugins`) and
  forwards `/api/v1/plugins/<id>/…` to `/run/rynas/plugins/<id>.sock` as
  `/v1/plugins/<id>/…` with `x-rynas-user`, after its own session, CSRF and device checks,
  streaming both ways like the file manager; no socket → 404 `plugin_not_installed`. The
  folder is root's (0755) and the socket root:rynas 0660, so only root places sockets there;
  rynas-photosd accepts only root and rynas-web's uid (`SO_PEERCRED`). The package's
  `Depends` pins rynas of the same version (set by `packaging/build-deb.sh`).
- State in `/var/lib/rynas-photos` and `/var/cache/rynas-photos`, the plugin's own systemd
  state and cache folders: `/var/lib/rynas` is root's 0700 and the plugin's user could not
  reach a folder inside it.
- Roles: the plugin is given the user name only. The administrator rule (rynasd's
  `roles.rs`) moves to a crate both share in M1, with the first administrator route (shared
  libraries).

## 2. Processes and identities (D-PH-PROC)

```
browser / app ─HTTPS─ rynas-web (rynas) ─Unix─ rynas-photosd (user rynas-photos)
                         session, device token     │  API, index, queue, thumbnails
                         x-rynas-user: alice        │
                                                    ├─ indexer threads (read-only)
                                                    ├─ face worker (lazy, own thread pool)
                                                    └─ ffmpeg (HEIC, video), spawned per job
originals for download/delete/move ──▶ rynasd ─▶ rynas-files-worker (uid alice)
```

- `rynas-photosd` runs as the system user **`rynas-photos`**, never root, with the rynasd-style
  hardening (`ProtectSystem=strict`, `ProtectHome=read-only`, `ReadWritePaths=` its state and
  cache only, `NoNewPrivileges`, seccomp `@system-service`, `PrivateNetwork=yes` unless the
  remote helper is enabled), plus self-applied Landlock.
- **Reading**: rynasd grants `rynas-photos` a read-only ACL (`r-x` on folders, default ACL
  `r--` on files) on every library root: each user's `Photos` and each shared photo library.
  Without that ACL the plugin cannot read a folder: no root needed, nothing to escalate.
- **Path safety** (the H1 lesson of `../phase2/photos.md` §3): every walk and open uses
  `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS` from the
  library root fd; a user replacing `Photos` with a link to `/` makes the library "missing",
  not a window on the host.
- **Writing originals** (delete, move to an album folder, rotate in place, upload): never by
  the plugin. It asks rynasd, which runs `rynas-files-worker` as the requesting user: the
  kernel's permissions decide, deletes go to the share's recycle bin, the audit line is the
  usual one.
- **Who may see what** is decided per request from rynas' own data, not from the cached
  index: personal library → its owner (plus albums and links they share); shared library →
  users and groups with read on that share in rynas' configuration (write → may upload,
  edit, delete). rynasd tells the plugin the effective rights on every change of users,
  groups or share permissions (event, not polling).

**Built in M1a (rynasd's side, `crates/rynasd/src/photos_plugin.rs`)**:

- **Installed** = `/usr/share/rynas/plugins/photos/manifest.toml` exists and the system group
  `rynas-photos` resolves. Not installed: rynasd does nothing at all (no mount, no ACL, no
  file); its two changing routes answer 409 `plugin_not_installed`.
- **Personal libraries**: every NAS user with a home. rynasd checks `~/Photos` itself (a
  user without one gets `root: null`, `error: "no Photos folder yet"`), then mounts it
  read-only at `/run/rynas/photos/roots/<user>` (root 0755) with the photo apps' helper
  (`rynasd photos-mount` in a transient unit, from a descriptor) and gives the group
  `rynas-photos` read on the user's own files (owner-only walk, once per start per target).
  A user who left passwd is unmounted and dropped. Readers and writers: the user.
- **Shared libraries**: the shares an administrator chose, kept in `<state>/photos/shared.json`
  (a share deleted from the configuration leaves the choice at the next sync). For each one
  rynasd adds a read entry for the group `rynas-photos` to the share's permissions (an apply of
  `shares`, so later applies keep it; administrators see it among the share's entries), then
  a read ACL on the tree (once per start per share). Readers and writers: the NAS users whose
  effective permission (`perm::effective`, groups from NSS) is RO/RW, writers RW only; an empty
  matrix names nobody.
- **The file**: `/run/rynas/photos/libraries.json` (root 0644, tmp + rename, revision + 1 at
  every write), then `POST /v1/plugins/photos/internal/sync` on the plugin's socket when it
  exists (systemd starts the plugin; a failure is only logged, the plugin reads the file when
  it starts anyway).
- **Sync**: one at a time, off the async threads for the walks; requests during a sync queue
  one more. Triggers: rynasd's start, the routes below, an upload into a user's `Photos`
  (`/home/Photos`, at most one sync a minute). No polling, no timers. M1c adds the triggers
  below.
- **Routes** (rynasd, administrators; forwarded by rynas-web as `/api/v1/...`, reads included
  in its administrator-only reads): `GET /v1/photos/libraries` (`PhotosAdmin`),
  `PUT /v1/photos/libraries/shared` (`SharedLibraries`, task `photos.libraries`),
  `POST /v1/photos/sync` (same task).

**Built in M1c (rynasd's side, `photos_plugin.rs`, `photos_watch.rs`)**:

- **Install and removal**: one inotify watch on the plugins' folders (`/usr/share/rynas/plugins`
  and the plugin's folder for the manifest, `/run/rynas/plugins` for the socket the package
  starts once its system user exists, and their parents for folders made or removed): system
  disk and `/run` only. An entry that matters, then two quiet seconds, then a sync. A sync that
  finds the plugin gone stops the recorder, unmounts the personal libraries and removes the
  libraries file. The group's share entries and read ACLs stay: the group stays with the
  package removed (system ids are not reused), nobody is in it, taking them back would walk
  every share's tree again, and a new install finds them in place.
- **More sync triggers**: an applied change of `users` (users and groups) or `shares`
  (rynasd's `after_apply`). Users and groups of a directory service change without an apply:
  the next sync sees them. A library's folder that came, went or changed disk (device and
  inode) after a change of the mounts: a volume mounted late, an encrypted folder unlocked.
- **A disk that is away**: a library on or below a mount point of `/etc/fstab` with nothing
  mounted on it, or in a locked encrypted folder, gets `root: null` with the reason. The empty
  folder of the disk below is never read as an empty library: the index keeps its photos with
  their albums, marks and edits.
- **Change recorder**: the plugin exits when idle, so rynasd records changes. One fanotify
  group (`FAN_REPORT_DFID_NAME`, else `FAN_REPORT_FID`, folder only) with a filesystem mark on
  the filesystem of every library's own folder (the user's real `Photos`, the share's folder),
  set again by each sync when the libraries moved. Events: create, delete, moved from/to,
  close after write. The folder's handle is opened through a descriptor of a library on the
  same filesystem (`open_by_handle_at`, matched by filesystem id; on btrfs a subvolume may
  report another id, then the btrfs libraries are tried) and named through `/proc/self/fd`;
  names are cached (4096, emptied when a folder moves or goes). Events outside the libraries
  and in or about skipped entries (hidden names, `@…`, `#snapshot`, `#recycle`, `lost+found`,
  `*.part`, `*.tmp`, `*.crdownload`, `~$…`) are dropped. A folder that appears is walked
  itself; any other event walks the entry's folder.
- **Debounce**: per library, 3 s after its last event, at most 30 s after its first; a folder
  below one already queued is merged; past 256 folders the whole library. Then
  `POST /v1/plugins/photos/internal/changed` (`Changed`: per library the folders, each walked
  again with what is below it, `""` = all; root only; systemd starts the plugin). With nothing
  queued there is no timer at all.
- **Missed events**: after rynasd's start (the first sync that finds the plugin installed) and
  after a full kernel queue, every library is queued whole once its disks are awake
  (`disk_standby::when_awake`: woken by the standby watcher's own turns that saw disk I/O, no
  loop of its own): never a spin-up for it.
- **Without fanotify** (old kernel, a filesystem that refuses the mark or has no file
  handles): the outcome is logged when it changes; uploads through the files API queue their
  folder directly, the catch-up after a start still runs. Folders mounted from another machine
  never produce events.

## 3. Storage layout (D-PH-DB, D-PH-CACHE)

| What | Where | Size for 53 000 photos |
|---|---|---|
| Index (SQLite, WAL) | `/var/lib/rynas-photos/index.db` (system disk / SSD) | ~150–300 MB with faces |
| Thumbnails | `/var/cache/rynas-photos/t/<aa>/<hash>-r<recipe>.jpg`, 360 px short side | ~2 GB (≈ 39 KB measured on 12 MP phone photos) |
| Previews | `/var/cache/rynas-photos/p/<aa>/<hash>-r<recipe>.jpg`, 1440 px short side | ~24 GB (≈ 450 KB measured, quality 80, 4:2:0: the size of the other libraries' previews) |
| Video posters + short previews | `/var/cache/rynas-photos/v/` | depends |
| Encoded videos (on demand, optional) | `/var/cache/rynas-photos/x/`, LRU with a cap | capped |

- Index and cache on the **system disk or an SSD pool**, chosen at setup with a size
  estimate; the HDD volumes are read only to index new files and to serve originals. Result:
  timeline, people, map, search and full-screen previews never wake a sleeping HDD.
- The cache is disposable: deleting it costs a rebuild, never data. The index holds user
  data (albums, favorites, names of people, edits): it is included in the rynas configuration
  backup (`.rynasbak`) as an optional part and snapshotted before plugin updates.
- `@eaDir` on volumes migrated from another NAS: its `SYNOPHOTO_THUMB_XL` (1280 px) and `_M`
  are taken as preview and thumbnail sources when present and newer than the original
  (read only), so a 53k migrated library gets its timeline in minutes, not hours.

### Schema (sketch)

```
library(id, kind: personal|shared, owner_uid?, share_id?, root, state)
asset(id, library_id, rel_path, dev, ino, size, mtime, hash_b3, kind: photo|video|live,
      mime, width, height, orientation, taken_at_utc, taken_tz, duration_ms,
      camera_make, camera_model, lens, iso, fnum, exposure, focal,
      lat, lon, place_id?, flags: favorite|archived|hidden|trashed, stack_id?, indexed_rev)
album(id, owner_uid, name, cover_asset, kind: manual|smart, rule_json?)
album_asset(album_id, asset_id, added_by, added_at)
album_member(album_id, uid|gid, role: viewer|contributor)
link(id, album_id|asset_set, token_hash, expires_at, password_hash?, allow_download)
face(id, asset_id, bbox, landmarks, quality, embedding BLOB, person_id?, assigned_by)
person(id, library_scope, name?, cover_face, hidden, merged_into?)
place(id, name, admin1, country)           -- offline reverse geocoding
tag(id, name) · asset_tag(asset_id, tag_id)
job(id, kind, asset_id, state, attempts, not_before)   -- the work queue
```

- Timeline query = covering index on `(library_id, taken_at_utc DESC, id)`; cursor paging by
  `(taken_at, id)`; a precomputed bucket table (per month: count, first id) for the scrubber.
- Embeddings stored as little-endian f32 (or f16) blobs; similarity search loaded in RAM by
  the face worker only (see §5).

## 4. Indexing pipeline (D-PH-WATCH, D-PH-DECODE)

```
event ─▶ discover ─▶ metadata ─▶ hash ─▶ thumbnail/preview ─▶ faces ─▶ (search embedding)
          stat/ino    nom-exif    BLAKE3   decode·resize·encode  detect·align·embed·cluster
```

**Events, not polling.** Sources in order of preference:
1. rynasd file events: every write by the files API (uploads from the app, copies, moves,
   deletes, renames) already passes through rynasd; the existing `photos::uploaded` batching
   (45 s window, 10 min cap) becomes a generic `photos::changed(library, paths)` sent to the
   plugin socket (which wakes it).
2. Samba writes: `vfs_full_audit` is too heavy; use fanotify on the library mount
   (`FAN_REPORT_DFID_NAME`, filesystem or mount mark, kernel ≥ 6.8 on btrfs subvolumes)
   from a tiny watcher in rynasd, which only forwards paths. Fallback when not available:
   rescan on demand.
3. Rescan: on the user's request, after a library is added, and at most once a day **only
   if the volume is already awake** (rynas knows disk power state). The rescan compares
   `(dev, ino, size, mtime)` with the index; on btrfs it can first ask for the changed
   files since the last generation (`BTRFS_IOC_TREE_SEARCH`, metadata only).

**Stages** (each a job kind in the queue, resumable, idempotent, priority to what the user is
looking at):
- *metadata*: `nom-exif` (already used by `rynas-files::media`) for EXIF/XMP/QuickTime; date
  with time zone (OffsetTimeOriginal, GPS time, file name patterns `IMG_20240101_…`, mtime as
  last resort); live photo pairing (same base name + content identifier, Samsung/Google
  motion photos with the video inside the JPEG); bursts and RAW+JPEG as stacks.
- *hash*: BLAKE3 of the whole file (multi-threaded, ~1 GB/s per core on a J4125 class CPU
  is not reached: disk bound) — identity for moves/renames, exact duplicates, and the
  checksum the app can send to skip uploads (D-PH-UPLOAD).
- *thumbnail/preview* (pure Rust path): `zune-jpeg` decode with DCT scaling (decode at 1/2,
  1/4, 1/8 directly), `fast_image_resize` (SSE4.1 on J4125, AVX2 elsewhere), `jpeg-encoder`
  out; PNG/WebP/GIF/TIFF via `image`/`zune-*`; RAW: the embedded JPEG preview from the
  TIFF/DNG structure (no development). HEIC/HEIF and AVIF from phones and videos go through
  **ffmpeg**, as `rynas-files::thumbs` already does (D-PH-DECODE); VAAPI on the iGPU when
  present.
- *faces*: on the 1440 px preview (never the original), see §5.
- *search embedding*: later milestone, see §6.

**Built in M1a (the plugin's side, `crates/rynas-photos`)**:

- **Library sync** (`sync.rs`): at every start and on `POST internal/sync` (root only: the
  peer's uid comes from `SO_PEERCRED` through axum's connect info; anyone else gets 403)
  the daemon reads `/run/rynas/photos/libraries.json` and applies it when its revision differs
  from the last applied (kept in `meta`): libraries upserted by key, readers replaced,
  libraries no longer listed deleted with their assets, `root: null` = `missing`. A missing
  file changes nothing (`/run` is empty for a moment after a boot). The route answers 202 at
  once; a library is walked when its root differs from the root of its last complete walk
  (`scanned_root`), so a new library or a moved root is walked, an unchanged one is not.
- **Visibility**: `libraries` and `status` count the libraries where the user is a reader;
  `status.queued` is the indexing work left in them.
- **Engine** (`work.rs`): one coordinator thread owns the writing connection; a pool of
  max(1, cores / 2) worker threads at nice 19 and best-effort I/O level 7 walks and runs the
  jobs; nothing on the async runtime. Jobs (`job` table, one per asset and kind) run metadata
  first, at most twice the pool size in flight; a failure retries after 30 s, then 120 s, and
  is left `failed` after 3 attempts. While anything is queued, running or being walked the
  daemon counts as busy: the idle exit starts when the queue drains. No polling: the
  coordinator sleeps on its channel, with a timer only while a retry waits.
- **discover** (`scan.rs`, `fsafe.rs`): from the root's descriptor (`O_DIRECTORY|O_NOFOLLOW`),
  each folder `openat(O_NOFOLLOW)`, links never followed, folders on another device skipped;
  names starting with `.`, `@eaDir`, `#snapshot`, `#recycle`, `@Recycle`, `lost+found` never
  walked; media by extension (photos, RAW, videos). The difference with the index is applied in
  one transaction: same `(dev, ino, size, mtime)` = nothing to do, changed or new = `meta` +
  `hash` jobs, a new path with the inode, size and time of a vanished one = a rename (same
  asset id), vanished = deleted — never below a folder that could not be read, and an
  interrupted walk applies nothing. Jobs open files with `openat2(RESOLVE_BENEATH |
  RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)`, by hand when it is missing.
- **meta** (`meta.rs`): `nom-exif`; date from `DateTimeOriginal` + `OffsetTimeOriginal` (the
  offset guessed from the GPS time when missing), else GPS time (UTC), else the container date
  of a video, else the file name, else mtime; `taken_src` says which. An EXIF date counts from
  1826 on (scanned photos dated by hand), except the days a clock that was never set gives
  (`CLOCK_NOT_SET`: 1904-01-01, 1969-12-31, 1970-01-01, 1980-01-01, 1980-01-06). A date that is
  an instant without a zone (a video's container, mtime, GPS time without an offset) shows in
  the NAS's zone, daylight saving of that day included. Schema 21 gives the videos already
  indexed that zone without opening them, and reads the photos' headers again once.
- **hash**: BLAKE3 of the whole file, 1 MiB reads, dropped from the page cache behind.
- **stacks** (`stacks.rs`): recomputed per library when its metadata changed and no `meta`
  job is left: RAW+JPEG, live photo (photo + video with one base name, the photo of kind
  `live` on top), bursts (`_BURST<id>`, `YYYYMMDD_HHMMSS_NNN`, or same camera + numbers in
  sequence + at most 1 s apart); `stack_id` = the top asset's id, `stack_kind` raw/live/burst.
  A member hands its marks, albums, covers, rating and description to the top (schema 20: once
  for the libraries already indexed); when the top's file is deleted alone they go to the member
  that stays (`stacks::pass_on`), and with the last one they go.
- Schema 2: `library.key/error/scanned_root/stacks_dirty` (root nullable, table rebuilt with
  foreign keys off), `library_reader`, `meta`, `asset.stack_kind/taken_src`, one job per
  asset and kind.

**Built in M1b (`thumb.rs`, `raw.rs`, `child.rs`)**:

- **Job** `thumb`, queued when a `hash` job stores a hash (migration 4 queued one for every
  hashed asset); FIFO after `meta` and `hash`, at most max(1, cores / 2) at once (1 below
  3 GiB of memory). The hidden video of a live photo gets its poster too (one cheap frame,
  useful when it is shown). A job whose renditions already exist for that hash (the same
  content elsewhere) only reads the small file back for its sizes and thumbhash.
- **Renditions**: thumb short side 360 px (long side ≤ 1440), preview short side 1440 px
  (long side ≤ 4096), never upscaled, nothing cropped; baseline JPEG q80 4:2:0
  (`jpeg-encoder`), Lanczos3 resize (`fast_image_resize`, SIMD chosen at run time), upright
  pixels, no metadata but the source ICC profile when ≤ 8 KiB (larger ones dropped, no color
  conversion yet). `thumbhash` of a ≤ 100x100 downscale of the thumb, on the asset.
- **Decoders**: JPEG with `jpeg-decoder` (zune-jpeg has no DCT scaling): 1/8, 1/4 or 1/2 when
  the shrink factor is ≥ 16, 8 or 4, CMYK/YCCK converted, ≤ 150 MP (≤ 50 MP and ≤ 256 scans
  when progressive), 12-bit refused; detected by content, not by name. PNG/WebP/GIF/TIFF with
  `image` (those codecs only): first frame, ≤ 50 MP (25 MP at 16 bits), 16 bits resized then
  reduced, alpha flattened onto #808080. EXIF orientation (all 8 values) from the metadata
  stage, applied after the resize. RAW: the largest embedded JPEG (TIFF IFDs, SubIFDs, Exif
  IFD, JpgFromRaw, JPEG strips; RAF's header) whose aspect ratio is the sensor's within 2% and
  short side ≥ 360, turned as the RAW says; CR3 and files without one fail with a reason (no
  RAW development). HEIC/HEIF/AVIF: `heif-dec` to a full-size JPEG of quality 92 in the
  private /tmp (grids, `irot`/`imir`, 10 bits, ICC kept, orientation reset to 1; on the DS920+
  0.5 s for a 12 MP phone photo, where `heif-thumbnailer`'s PNG took 1.9 s), then the JPEG
  path, no EXIF orientation on top. Video: `ffmpeg` keyframe at 1 s (0 under
  2 s, then 0 when nothing came), autorotated, bounded to 4096 px, PQ/HLG tone mapped
  (`zscale` + `tonemap=hable`) when `ffprobe` says so; a stream whose color description says
  "reserved" (some phone and messaging apps) gets `h264_metadata`/`hevc_metadata` as an input
  filter marking it unspecified, else ffmpeg stops with "Invalid color space".
- **By content** (0.9.51): a picture is what its first 64 bytes say (`meta::sniff`: JPEG, PNG,
  GIF, WebP, TIFF, and the `ftyp` brands of HEIC/HEIF/AVIF), whatever its extension: a HEIC
  exported as `.jpg` goes to `heif-dec` and its MIME type is `image/heic` (the viewer then
  shows the preview, not the original). A JPEG with a sound header (≤ 50 MP) that the decoder
  refuses (damaged or cut data) is drawn by `ffmpeg` (`-noautorotate`, the EXIF orientation
  applied afterwards). Schema 11 reads again the items whose renditions failed.
- **Helpers** (`child.rs`): the original goes to the child as descriptor 3 (`/proc/self/fd/3`),
  never by a path; own process group killed after 60 s (photo) / 120 s (video), empty
  environment, stdout/stderr bounded, the worker's low priority inherited; heif-dec's
  JPEG in the private /tmp, removed always. A missing tool fails the job
  (`thumb_error` "… not installed"); installing the package (`Recommends`) requeues those at
  the next start. A file that crashes the daemon (panic = abort) counts as an attempt at each
  start and is left failed after 3.
- **`@eaDir`**: `<dir>/@eaDir/<name>/SYNOPHOTO_THUMB_XL.jpg` (opened beneath the root) is the
  source of both renditions, and the original is not read, when it is newer than the original,
  its aspect ratio is the upright original's within 2% (a video's either way round) and its
  short side ≥ 1280 (the preview is then 1280). The format of `SYNOINDEX_MEDIA_INFO` is not
  known: it is not read.
- **Cache**: `<cache>/t|p/<h0h1>/<blake3>-r<recipe>.jpg`, written to a temporary name and
  renamed, 0600; `--cache-dir` (default `/var/cache/rynas-photos`). A recipe bump requeues
  every asset of an older one at start. Swept once the queue is idle after a walk that changed
  or removed files or a new libraries file: files of hashes no asset has, of other recipes,
  and stale temporaries; files younger than a minute stay.
- **Routes**: `GET asset/{id}/thumb` and `/preview`: 404 unless the user reads the asset's
  library, 404 `not generated yet` until made; streamed, `image/jpeg`,
  `ETag: "<hash>-r<recipe>-t|p"`, `Cache-Control: private, max-age=31536000, immutable`, 304
  on a matching `If-None-Match`.
- Schema 4: `asset.thumbhash/thumb_w/thumb_h/preview_w/preview_h/thumb_rev/thumb_error`.

**Built in M1c, the plugin's side (`dirty.rs`, `scan.rs`, `work.rs`)**:

- **Route** `POST internal/changed` (root only, like `internal/sync`), body `Changed`: per
  library key the folders that changed, relative to the root (`""` or none = the whole
  library). Unknown keys and folders with `..` are ignored; the answer is 202 at once.
- **Dirty folders** (`dirty` table, schema 5): each request is recorded before any walk, so an
  idle exit or a crash loses nothing. Recording a folder drops the rows below it; a batch
  walks only the due folders no other due folder covers, one batch per library at a time.
  Every recording takes a new `seq`, and a row is cleared after its walk only when its `seq`
  is unchanged: a change reported during the walk gets a walk of its own. A library never
  walked completely under its root (new or moved) is recorded as `""` at each sync; one whose
  walk hit unreadable folders at the next new revision of the libraries, or 12 hours later. Migration 5 records `""` once for every library already
  walked (before it a library was walked only once, so later files were never seen).
- **Folder walks**: the folder is reached from the root's descriptor one name at a time
  (`O_NOFOLLOW`, same device, skipped names refused); a folder that is gone, a link, a
  skipped name or another filesystem is an empty complete walk, so what the index holds below
  it is removed. The difference is applied only below the folder (range on `rel_path`, no
  `LIKE`); a new file whose inode, size and time match a row outside the folder whose path no
  longer opens beneath the root moved in and keeps its id (a hard link stays a new asset); so
  does a file moved between two folders of one batch, whichever is applied first. The device
  number alone is no change: btrfs gives a subvolume another one at each mount.
  Only a walk of the whole library sets `scanned_root`.
- **Files still being written**: a media file modified less than 2 s before the walk is
  neither added nor removed; its folder is recorded again with `not_before` 3 s later, and the
  coordinator's timer covers it like a job retry. A time in the future counts by the `ctime`.
- **A missing library** (its root does not open) is ready again when a sync or a reported
  change finds the root there; its failed jobs are queued again.

Target throughput to verify in M1 on the DS920+ (estimate, not measured): JPEG 12 MP with
DCT-scaled decode ~25–40 photos/s over 4 cores; HEIC via ffmpeg ~5–10/s; first pass of 53k
photos well under an hour without faces when `@eaDir` thumbnails exist.

## 5. Faces (D-PH-FDET, D-PH-FREC, D-PH-FCLUST, D-PH-WEAK)

Stack (decisions of 2026-11-30, research in `../research/photos-native.md`, "Faces"):
- one recognizer, **EdgeFace-XS** (512-d, 154 MFLOPs), downloaded on first use with pinned
  SHA-256 (its weight license is conflicting, so it never ships in the package);
- detector by profile: **light** = YuNet everywhere + YOLOv5n-face second pass on photos with
  small or low-score faces; **standard** = YOLOv5n-face; **quality** (helper) = YOLOv5s-face.
  The recognizer is the same in every profile: switching profile never re-embeds;
- profile chosen from the hardware (light under 3 GB RAM), faces off by default under 3 GB,
  face jobs in a night window there, optional desktop helper for the first pass (D-PH-WEAK);
- alignment, cosine and tract plumbing from ryface's `ryface-vision`;
- estimates to measure in M5: ~2–4 h for 53 000 photos on a J4125 (standard), ~3–5 h of CPU
  on a J1800 (light, spread over nights), 15–30 min with the helper.

Fixed independently of the models:
- detection on the preview, resized to the detector's input; faces below a minimum size or
  quality (blur, pose from landmarks) are kept but excluded from clustering;
- embeddings L2-normalized; similarity = dot product with SIMD over a flat in-RAM matrix
  (100 000 faces × 512 × f16 = ~100 MB, × 128 × f32 = ~50 MB): brute force answers in
  milliseconds at this scale, no vector database;
- **incremental clustering**: a new face joins the nearest person when above a threshold and
  close to enough members; otherwise it waits in a pool clustered in batches; user actions
  (name, merge, "not this person", hide) are constraints the clustering never overrides;
- people are **per library scope**: a personal library's people are private to its owner;
  a shared library has its own people, visible to who can see the library.

## 6. Search

- Phase 1: structured search with no model: date ranges, place (offline reverse geocoding
  from an embedded GeoNames cities table with a k-d tree), camera/lens, file type, album,
  person, favorites, text in file names and EXIF/XMP descriptions; SQLite FTS5.
- Later (D-PH-SEARCH): text-to-image search with a multilingual SigLIP-class model, same
  lazy-worker pattern, optional because of its weight; can run on the remote helper.

## 7. Remote helper (D-PH-REMOTE)

A `rynas-photos-helper` binary (same crate, other entry point) that a desktop with a big CPU
or a GPU runs during a first indexing: the NAS sends previews (never originals) over the
rynas TLS channel with a device token, the helper returns face boxes and embeddings (and
later search embeddings). Optional, off by default; the NAS always works alone.

## 8. API (served by `rynas-photosd`, proxied at `/api/v1/plugins/photos`)

| Route | Use |
|---|---|
| `GET timeline?space=all\|mine\|shared` | months newest first, each with its version and its days `[day, items, sum of aspect ratios × 1000]` (layout of the whole library before any month loads); ETag, 304 while unchanged |
| `GET timeline/{YYYY-MM}?space&v` | one month column by column (`id`, `t` local time, `r` ratio, `f` flags, `dur`, `th` thumbhash, `sk` stack size, `tv` rendition version); immutable with `v` |
| `GET asset/{id}` · `GET asset/{id}/thumb\|preview\|original` | info panel; renditions (`?v=` from the month, immutable); the original beneath the library root with byte ranges, `?download=1` as an attachment, sandboxed |
| `GET libraries` | **built (0.9.45)**: each library the user reads with `path`, the file manager's name for it (`/home/Photos`, `/<share>`), and `writable`, so a client knows which library an upload folder belongs to |
| `GET asset/{id}/motion` | **built (0.9.45)**: the clip of a live photo (the video of its stack) or of a motion photo with its clip inside the picture: Google's `MicroVideoOffset`, the Motion Photo `Container` item, Samsung's `MotionPhoto_Data` trailer entry (only the first 256 KiB and the trailer are read, the clip must start with a video `ftyp`); the offset and length are in the index (`motion_offset`, `motion_length`), the asset is flagged `LIVE`, `asset/{id}` says `motion`. Not in the month's columns: the viewer asks for the details anyway |
| `GET folders?library=&path=` | **built (0.9.45)**: a folder as on the disk from the index alone (its folders with items below and the newest as cover, its photos as month columns, archived ones too); without `library` the user's libraries |
| Ultra HDR | previews keep the gain map of an Ultra HDR JPEG (otherwise HDR shows only on the original) |
| `GET timeline?view=timeline\|favorites\|archive` | **built (0.9.43)**: the views of the user's own marks; the timeline leaves out what they archived, favorites include archived ones; `f` carries `FAVORITE` |
| `POST assets/mark {ids, favorite?, archived?}` | **built (0.9.43)**: per-user marks (table `mark`, one row per user and stack top, dropped when both are off), reading the library is enough; a stack follows its top |
| `POST assets/files {ids}` | **built (0.9.43)**: the selection's files as the file manager names them (`/home/Photos/…`, `/<share>/…`), stack members included, and whether all are writable; the client deletes them with the file manager's `jobs/new` (`op: delete`) as the user: the kernel decides, the files go to the shares' recycle bins (the client says so before, and warns when a share has none) |
| `GET assets/download?ids=` | **built (0.9.43)**: the originals (stacks whole) as one streamed zip (stored, names made unique), read beneath the library roots; the idle exit waits for the whole archive |
| `PATCH asset/{id}` | hide (locked folder, M8), date/place/description fix (M3) |
| `POST assets/move` | through rynasd + files worker as the user |
| `albums*`, `links*` | albums, members, shared links |
| `people*` | list, rename, merge, split, hide, faces of a person |
| `search?q&…` | structured search |
| `libraries*` (admin) | add/remove shared libraries, state, rescan |
| `upload/check` | which BLAKE3 hashes already exist (for the app) |
| `events` (SSE) | indexing progress, new items |

Thumbnails and previews accept the same session cookie or device bearer token as the files
API, so the Android app reuses its authenticated image loader.

## Albums and search (M3, 0.9.52)

- **Albums** (`albums.rs`, schema 12): `album` (owner, name, kind manual|smart|folder, query,
  library and path, cover) and `album_asset` (stack tops). Each user's own until M4. An album
  is a condition on the timeline's rows (`timeline::Scope::Rows`): manual = its tops, smart =
  its search, folder = `library_id` and a path prefix (LIKE, escaped). Counts, dates and the
  cover cover only what the user reads now. Routes: `GET|POST albums`, `GET|PATCH|DELETE
  albums/{id}`, `POST albums/{id}/add|remove`; `timeline?album=` and `timeline/{m}?album=`.
- **Search** (`search.rs`): `timeline?q=`. Words go to an FTS5 table `asset_fts` (path, camera,
  lens; `unicode61 remove_diacritics 2`, prefix terms) kept by triggers on `asset`; filters
  become SQL conditions (date ranges in local time, type, favorite of the asking user, album
  name). Values are SQL literals quoted and escaped in one place; FTS terms are quoted strings,
  so nothing typed is SQL or FTS syntax. A search it cannot read answers 400.

## Edits and XMP (M3, 0.9.53)

- **Edits** (`edits.rs`, schema 13, `POST assets/edit`): rating, description, date taken with
  its zone (or a shift of many dates), place; Undo edits. Kept in `asset_edit`, shared by who
  reads the library, made by who may write it (`library_reader.write`); a stack's rating and
  description sit on its top, its date and place on every member. A trigger puts the edited
  date and place back whenever the metadata are read again; Undo drops the edits, queues the
  members' metadata and wakes the coordinator. Rating 0 and an empty description are edits
  too: they hide what the file says. The files are not written (XMP write-back comes later).
- **XMP read** (`xmp.rs`): `xmp:Rating` and `dc:description` from a sidecar (`IMG.jpg.xmp`,
  `IMG.xmp`, opened beneath the root; it wins) or the JPEG's APP1 packet, into `asset.rating`
  and `asset.description`; schema 13 reads every photo's metadata again once. A sidecar
  changed alone is read at the next reading of its photo.
- **Search**: `rating:N` (at least N, `rating:0` none) and `description:`; free words find
  descriptions too (FTS5 column `text` = the edit, else the file's).

## Places (M3, 0.9.53)

- **Offline reverse geocoding** (`geo.rs`, D-PH-GEO): GeoNames cities500 (CC BY 4.0) without
  sections of towns, historical, abandoned or destroyed places, built at package time by
  `tools/geo/build_places.py` into `/usr/share/rynas-photos/places.bin` (about 5.7 MB: places,
  regions, countries, names); a package built without the network has an empty file and
  photos then get no place names. Read on the first lookup into a grid of one-degree cells
  (instead of the k-d tree of D-PH-GEO: same answers, simpler); the nearest place within 40 km.
- An asset's `place_city`, `place_admin`, `place_cc` and `place_country` (English) follow its
  coordinates: set when its metadata are read and when its place is edited; every asset again
  when the places file changes (`meta` key `places`).
- `GET places`: the places of the user's photos (stack tops, not archived), most photos first,
  at most 500, each with its newest photo. Search `place:` (town, region, English country).
  The interface writes the country in its own language (`Intl.DisplayNames`) and the town and
  region in Italian, Russian or Chinese where GeoNames has a name of their own (alternateNamesV2,
  the everyday "short" name first: Roma, Lombardia, Monaco di Baviera), else the international
  one; `place_local` keeps them and the search finds them too. The CI caches GeoNames' files
  for a month.

## Shared albums (M4, 0.9.54)

- `album_member` (album, user, role viewer|contributor|editor) and `album_asset.added_by`
  (schema 14). Only manual albums are shared. Each item shows to everyone who sees the album
  while the user who put it in still reads it, so an owner shares photos of their personal
  library and a member sees them without reading that library; when the adder loses access
  the item leaves the album for everyone. `albums::reader_for` answers whose rights let a user
  see an asset (their own, else the adder's through an album shared with them): thumbnails,
  previews, the details (without the adder's marks or edit rights), originals, clips and the
  zip download go through it; marks, edits and deletions never do.
- Roles: viewer sees and downloads; contributor also adds photos they read and takes out what
  they added; editor also takes out anything, renames and picks the cover; the owner also
  shares, edits a smart album's search and deletes. A member's Delete leaves the album.
  `PUT albums/{id}/members` (owner), `GET users` (who reads a photo library here).

## Public links (M4, 0.9.54)

- `share_link` (schema 15): a random 128-bit key (22 URL-safe characters), the album, an end,
  an argon2 password hash, downloads allowed, location shown. Any album of its owner; what it
  shows is the album as the owner reads it now (a photo they lose leaves the link), each photo
  with the rights of who added it.
- rynas-web: `/s/<key>` (and `/s/<key>/asset/<id>`) is a small page with the Photos module in
  link mode (`<rynas-photos share>`); `/api/v1/public/photos/<key>/…` is forwarded outside the
  session, GET/POST only, bodies ≤ 4 KiB, without a user and without the session cookie; the
  link's own cookie (`rynas_share`, HttpOnly, path-scoped to that link's API) goes as
  `x-rynas-share-token`, and only that cookie may come back.
- rynas-photosd (`share.rs`): every public request checks the key, the end and, with a
  password, the token `<end>.<blake3 keyed MAC(key|end|password hash)>` (secret in `meta`,
  a new password closes old tokens; 7 days at most); 5 wrong passwords per minute then 429;
  every asset asked for must belong to the link's album. Answers carry no library, folder or
  owner's marks; with the location hidden, no coordinates or places, and in originals these are
  sent as zeros (`send_file` masks): a JPEG's GPS IFD, its XMP packets and IPTC blocks that name
  a place (city and region too), the same in the further pictures inside it, a video's
  `©xyz`/`loci`/ISO 6709 strings and every metadata box not known to say something else (a
  motion photo's clip too). A picture that cannot be blanked, or whose headers cannot be
  followed, is downloaded as its preview. A video that cannot (a camera's or a drone's telemetry
  track, position subtitles, MKV and other containers) goes out as its converted copy, never as
  the original: 503 while the copy is being made, 403 when it cannot be made, and the page says
  which. Downloads of originals only when the link allows them.
- Not yet: the administrators' per-library "no public links" restriction (D-PH-PERM), upload
  from links, link notifications.

## Import from Synology Photos (M8)

- `tools/import/synology-photos-export.sh`, run on the Synology NAS as an administrator, reads
  Synology Photos' PostgreSQL database `synofoto` in a read-only transaction and prints one
  JSON (`format: synology-photos-1`): users (`user_info`; id 0 is the shared space), folders
  (paths below each space's root), files (`unit`: folder, name, size, item), albums
  (`normal_album` with their items in order), favorites and named people. A library of 53,691
  files is about 7 MB.
- `POST import/synology-photos` (`import.rs`, body ≤ 64 MiB): for the Synology user of the asking
  user's name, each album item's first file is found among the photos the user sees here, by
  its path inside a library (the personal space's `PhotoLibrary/…` below `~/Photos`, the shared
  space's folders below the shared library), else by name and size when only one photo has
  them; albums of the same name are completed (the import runs again after more copies),
  favorites are marked. People's names wait for faces (M5). Immich comes later.

## Videos a browser cannot play (M7, 0.9.55)

- The viewer plays the original; when the browser fails (HEVC in Firefox, a codec it lacks) it
  asks `asset/{id}/play/status` (`video.rs`), which queues a copy and answers its state
  (waiting, working with a percentage from ffmpeg's `-progress`, ready, failed), polled every
  2 s; once ready `asset/{id}/play` is the copy (ranges, seekable). Public links have both too.
- The copy: ffmpeg in software, H.264 High CRF 23 `veryfast`, at most 1920 px wide, AAC 128k
  stereo, `-map_metadata -1` (no location), `+faststart`; PQ/HLG tone mapped; one at a time in
  a thread of the daemon (counted as activity, so it does not leave meanwhile), timeout twenty
  times the length (2 min to 6 h). Kept in `<cache>/v/<h0h1>/<hash>-v<recipe>.mp4`, the cache of
  copies under 4 GiB (oldest out). A failed copy stays failed until the daemon starts again.
- Not yet: VAAPI (the unit's `PrivateDevices` hides `/dev/dri`; to measure on the DS920+ first),
  short hover previews.
