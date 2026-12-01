# Photos — timeline and viewer research (M2)

Date: 2026-12-01. Sources: Immich source (`web/src/lib/managers/timeline-manager`,
`components/timeline/Scrubber.svelte`, `server/src/dtos/time-bucket.dto.ts`, PRs #10646 and
#16446, discussion #24371), Ente source (`web/apps/photos`), PhotoPrism docs and PR #3436,
Flickr's `justified-layout`, a large cloud photo service's engineering article on its web
grid, and a NAS vendor's photo app API.

## What the others do

| Topic | Findings |
|---|---|
| Buckets | Month buckets with counts first (Immich `timeline/buckets`); one vendor app sends day counts grouped in sections of ~100–175 items; the cloud service sends sections with counts only and estimates heights from count × average ratio |
| Bucket contents | Immich: one month as **parallel arrays** (id, ratio, flags, thumbhash, time, offset, duration, stack, live id) built as JSON inside the database, ~200 B/item with UUIDs; Ente syncs the whole library (E2E, no buckets); PhotoPrism offset pages |
| Placeholder height | Immich: `rows = ceil(1.05·count·H/W)`; the cloud service: count × guessed ratio, "often wrong by tens of thousands of pixels" and corrected while scrolling |
| Layout | Justified rows; Immich 235 px desktop / 100 px mobile, spacing 2, per-day layout with short days packed side by side, layout in Rust/wasm (~100 k boxes < 1 ms); the cloud service: minimum-badness line wrap per section (10 ms per 1 k photos), days within sections, full layout only for the visible section after resize |
| Scroll stability | A section's height change shifts the sections below in the same frame; above the viewport `scrollBy(delta)`; position kept as (month, fraction) |
| Virtualization | Absolutely positioned sections/days/tiles with `contain`; ~50 tiles in the DOM (cloud service); Immich: own geometry (no observers), ±500 px margins, binary search inside a day, far months keep estimates; PhotoPrism: one observer on every few cards, visible ±4 |
| Scrubber | Segments proportional to pixel height; year labels ≥ 16 px apart, month dots ≥ 8 px; hover label "Month Year"; on touch a 20 px overlay only while scrolling |
| Thumbnails | Immich 250 px WebP + 1440 px preview, thumbhash on canvas with 100 ms fade, service worker to abort off-screen fetches; cloud service: 2× for HiDPI, tiny placeholders 4–5 screens ahead in the scroll direction, no full thumbs while scrubbing fast, pixelated (not blurred) placeholders; cache keys with hash or mtime in the URL |
| HTTP | HTTP/1.1 allows 6 connections per host: a burst of thumbs queues behind off-screen ones → cancel, priority queue, HTTP/2 over TLS |
| Viewer | Preload ±1 (thumb, then preview), cancel the other direction; zoom loads the original; video direct with Range when the browser decodes it, else a transcode; live photo plays on hover of its badge; keys ←/→ Esc f i z Delete Space ?; info: date+zone, file, size, resolution, camera, lens, exposure, map, people, albums |
| Selection | Shift range with hover preview, day header checkboxes, Ctrl+A, Esc, action bar replacing the header |
| Pitfalls fixed | Too many DOM nodes (crash at 10 k tiles), months above the viewport resizing, layout of every month at once, per-item objects on the server, thumb queue stuck behind off-screen requests, skeleton flicker on short jumps (show after 300 ms), large libraries reloading on mobile launch |

## Design for rynas (M2)

**API** (plugin, proxied at `/api/v1/plugins/photos`):

- `GET timeline?space=mine|shared` → `{gen, buckets:[{m:"2024-07", n, v, days:[[d, n, rsum]]}]}`:
  per-day count and **sum of aspect ratios** (after orientation), so the placeholder height
  per day is almost exact (`header + ceil(rsum·H/W)·H`); `v` per bucket, `gen` per answer;
  ETag = hash of the answer, `private, no-cache` (an unchanged library answers 304).
- `GET timeline/{YYYY-MM}?space=…&v=…` → columnar: `id[]`, `t[]` (local seconds), `r[]`
  (ratio ×1000), `f[]` (bits: video, favorite, archived, hidden, live, raw, stack), `dur[]`,
  `th[]` (thumbhash base64), `sk[]` (stack size), `tv[]` (rendition version); `v` in the URL
  makes it immutable for a year.
- Thumb/preview URLs carry the rendition version: immutable (as today).

**Layout**: justified rows per day (target 220 px desktop, 112 px under 768 px, spacing 3,
greedy rows, widow row left-aligned at target height), short days packed side by side,
written in Rust inside the Photos wasm; far months keep the estimate.

**Virtualization**: absolutely positioned month sections (`contain: strict`), visible window
from geometry with binary search, tiles within ±1 viewport (~300 nodes), month metadata
within ±2 viewports with an LRU of 24 months, `rAF`-throttled, resize debounced 250 ms and the
visible month laid out first, `overflow-anchor: none` with explicit `scrollBy` corrections.

**Images**: thumbhash drawn at once; thumbs through a queue (≤ 6 in flight, nearest first),
`src` cleared when a tile leaves the window; no thumbs while scrolling faster than ~3
viewports/s; `decode()` then a 100 ms fade.

**Scrubber**: segments proportional to pixel height, year labels ≥ 16 px apart, month dots ≥
8 px, hover/drag label, (month, fraction) state, keyboard.

**Viewer**: preview ±1 preloaded (thumb first), zoom past preview resolution loads the
original (a full-size JPEG for HEIC/RAW), video direct with Range, live photo on its badge,
keys ←/→ Esc f i z Delete d Space, info panel (date+zone, file and folder, size, resolution,
camera, lens, exposure, place, stack members).

**Selection**: shift range with preview, day and month checkboxes, Ctrl+A, Esc, sticky action
bar (favorite, archive, hide, delete to the recycle bin, download).
