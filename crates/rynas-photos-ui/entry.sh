#!/bin/sh
# Trunk post_build hook: writes the hashed names of the wasm loader, the wasm and the stylesheet into
# rynas-photos.js, renames it after its contents (rynas-web serves hashed names as immutable)
# and records the name in entry.txt, which packaging/build-deb.sh puts in the manifest (`ui`).
set -eu
cd "$TRUNK_STAGING_DIR"
loader=$(ls rynas-photos-ui*.js | grep -v _bg | head -1)
wasm=$(ls rynas-photos-ui*_bg.wasm | head -1)
css=$(ls photos*.css | head -1)
[ -n "$loader" ] && [ -n "$wasm" ] && [ -n "$css" ] || { echo "entry.sh: no loader, wasm or stylesheet" >&2; exit 1; }
sed -i "s#__LOADER__#$loader#; s#__WASM__#$wasm#; s#__CSS__#$css#" rynas-photos.js
! grep -q "__[A-Z]*__" rynas-photos.js || { echo "entry.sh: a name was not set" >&2; exit 1; }
hash=$(sha256sum rynas-photos.js | cut -c1-16)
mv rynas-photos.js "rynas-photos-$hash.js"
printf '%s\n' "rynas-photos-$hash.js" > entry.txt
