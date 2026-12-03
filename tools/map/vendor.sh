#!/usr/bin/env bash
# Vendors the map's browser side into crates/rynas-photos-ui/map/ (served by the NAS: the map
# works without the internet). Pinned versions, each tarball checked against npm's integrity:
#   MapLibre GL JS (BSD-3-Clause)  the renderer, an ES module and its worker module
#   PMTiles (BSD-3-Clause)          reads the map file with HTTP range requests
#   @protomaps/basemaps (BSD-3)     the style's layers, in the user's language
#   protomaps/basemaps-assets       glyphs (Noto Sans, OFL-1.1) and sprites (CC0)
# The two IIFE builds get an `export default` so the glue (map.js) can import them; source map
# comments are dropped. Glyphs: only the Latin, Greek and Cyrillic ranges and punctuation
# (CJK is drawn with the browser's fonts, MapLibre's localIdeographFontFamily); a missing
# range is answered empty by map.js. Font folders lose their spaces (the NAS serves plain names).
# Run again after changing a version; commit the result.
set -euo pipefail
MAPLIBRE=6.20.0
MAPLIBRE_SRI=sha512-7manvqXeNoN0mKRzenYDopk
PMTILES=4.5.0
PMTILES_SRI=sha512-CBeD4SoUluFziGdy/8k7FOj
BASEMAPS=5.7.2
BASEMAPS_SRI=sha512-K1Yk6bWdULulYg+R2QRVXx4
ASSETS=028c18f713baecad011301ff7a69acc39bcc2ae7
RANGES="0-255 256-511 512-767 768-1023 1024-1279 7680-7935 8192-8447"

cd "$(dirname "$0")/../.."
OUT=crates/rynas-photos-ui/map
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

fetch_npm() { # name version sri-prefix dir
    local url="https://registry.npmjs.org/$1/-/$(basename "$1")-$2.tgz"
    curl -fsSL "$url" -o "$TMP/$4.tgz"
    local sri="sha512-$(openssl dgst -sha512 -binary "$TMP/$4.tgz" | base64 -w0)"
    [[ "$sri" == "$3"* ]] || { echo "integrity mismatch for $1 $2: $sri" >&2; exit 1; }
    mkdir -p "$TMP/$4"
    tar xzf "$TMP/$4.tgz" -C "$TMP/$4"
}
fetch_npm maplibre-gl "$MAPLIBRE" "$MAPLIBRE_SRI" maplibre
fetch_npm pmtiles "$PMTILES" "$PMTILES_SRI" pmtiles
fetch_npm @protomaps/basemaps "$BASEMAPS" "$BASEMAPS_SRI" basemaps
curl -fsSL "https://codeload.github.com/protomaps/basemaps-assets/tar.gz/$ASSETS" | tar xz -C "$TMP"
A=$(echo "$TMP"/basemaps-assets-*)

find "$OUT" -mindepth 1 -not -name map.js -not -name README.md -delete 2>/dev/null || true
mkdir -p "$OUT/fonts" "$OUT/sprites"
nomap() { sed '/^\/\/# sourceMappingURL=/d'; }
nomap < "$TMP/maplibre/package/dist/maplibre-gl.mjs" > "$OUT/maplibre-gl.mjs"
nomap < "$TMP/maplibre/package/dist/maplibre-gl-worker.mjs" > "$OUT/maplibre-gl-worker.mjs"
cp "$TMP/maplibre/package/dist/maplibre-gl.css" "$OUT/"
{ nomap < "$TMP/pmtiles/package/dist/pmtiles.js"; echo "export default pmtiles;"; } > "$OUT/pmtiles.mjs"
{ nomap < "$TMP/basemaps/package/dist/basemaps.js"; echo "export default basemaps;"; } > "$OUT/basemaps.mjs"
for f in "Noto Sans Regular" "Noto Sans Medium" "Noto Sans Italic"; do
    d="$OUT/fonts/$(echo "$f" | sed 's/Noto Sans /NotoSans-/')"
    mkdir -p "$d"
    for r in $RANGES; do cp "$A/fonts/$f/$r.pbf" "$d/"; done
done
for s in light dark; do
    for x in "" "@2x"; do cp "$A/sprites/v4/$s$x.json" "$A/sprites/v4/$s$x.png" "$OUT/sprites/"; done
done
{
    echo "MapLibre GL JS $MAPLIBRE, BSD-3-Clause:"; cat "$TMP/maplibre/package/LICENSE.txt"; echo
    echo "PMTiles $PMTILES, BSD-3-Clause:"; cat "$TMP/pmtiles/package/LICENSE" 2>/dev/null || echo "(see https://github.com/protomaps/PMTiles)"; echo
    echo "@protomaps/basemaps $BASEMAPS, BSD-3-Clause:"; cat "$TMP/basemaps/package/LICENSE" 2>/dev/null || echo "(see https://github.com/protomaps/basemaps)"; echo
    echo "Noto Sans glyphs (protomaps/basemaps-assets $ASSETS), SIL Open Font License 1.1:"; cat "$A/fonts/OFL.txt"; echo
    echo "Sprites (protomaps/basemaps-assets $ASSETS): CC0 1.0."
} > "$OUT/LICENSES.txt"
du -sh "$OUT"
