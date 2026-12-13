#!/bin/sh
# Trunk post_build hook: writes the hashed names of the wasm loader, the wasm and the stylesheet into
# rynas-surveillance.js, renames it after its contents (rynas-web serves hashed names as immutable)
# and records the name in entry.txt, which packaging/build-deb.sh puts in the manifest (`ui`).
set -eu
cd "$TRUNK_STAGING_DIR"
loader=$(ls rynas-surveillance-ui*.js | grep -v _bg | head -1)
wasm=$(ls rynas-surveillance-ui*_bg.wasm | head -1)
css=$(ls surveillance*.css | head -1)
[ -n "$loader" ] && [ -n "$wasm" ] && [ -n "$css" ] || { echo "entry.sh: no loader, wasm or stylesheet" >&2; exit 1; }
sed -i "s#__LOADER__#$loader#; s#__WASM__#$wasm#; s#__CSS__#$css#" rynas-surveillance.js
! grep -q "__[A-Z]*__" rynas-surveillance.js || { echo "entry.sh: a name was not set" >&2; exit 1; }
hash=$(sha256sum rynas-surveillance.js | cut -c1-16)
mv rynas-surveillance.js "rynas-surveillance-$hash.js"
printf '%s\n' "rynas-surveillance-$hash.js" > entry.txt
