#!/usr/bin/env bash
# Downloads upstream rclone's .deb files of versions.env into $1 and checks them: the pinned
# SHA-256, then the package's own fields (rclone, the version, the architecture). Nothing is
# installed. Used by release.yml (job "apt") before the files are re-hosted, and by hand:
#   packaging/rclone/fetch.sh <output dir>
set -euo pipefail
OUT=${1:?usage: fetch.sh <output dir>}
HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=versions.env
. "$HERE/versions.env"
BASE=https://github.com/rclone/rclone/releases/download/v$RCLONE_VERSION
mkdir -p "$OUT"
for arch in amd64 arm64; do
    f=rclone-v$RCLONE_VERSION-linux-$arch.deb
    case $arch in amd64) sum=$RCLONE_SHA256_AMD64 ;; arm64) sum=$RCLONE_SHA256_ARM64 ;; esac
    curl -fsSL --retry 3 -o "$OUT/$f.part" "$BASE/$f"
    echo "$sum  $OUT/$f.part" | sha256sum -c --quiet - || { rm -f "$OUT/$f.part"; echo "$f: checksum differs from versions.env" >&2; exit 1; }
    mv "$OUT/$f.part" "$OUT/$f"
    if command -v dpkg-deb >/dev/null; then
        [ "$(dpkg-deb -f "$OUT/$f" Package)" = rclone ] || { echo "$f: not the package rclone" >&2; exit 1; }
        [ "$(dpkg-deb -f "$OUT/$f" Version)" = "$RCLONE_VERSION" ] || { echo "$f: not version $RCLONE_VERSION" >&2; exit 1; }
        [ "$(dpkg-deb -f "$OUT/$f" Architecture)" = "$arch" ] || { echo "$f: not $arch" >&2; exit 1; }
    fi
    echo "rclone $RCLONE_VERSION $arch: $f"
done
(cd "$OUT" && sha256sum -- rclone-v"$RCLONE_VERSION"-linux-*.deb > SHA256SUMS)
