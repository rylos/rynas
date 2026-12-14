#!/usr/bin/env bash
# Compares versions.env with upstream rclone's latest release. Up to date: exit 0. Newer:
# exit 1 with what to bump; with --bump, versions.env is rewritten instead (exit 0), its
# checksums taken from upstream's SHA256SUMS once its signature checked out with the pinned
# release key (gpgv, rclone-release-key.asc). Never trusts an unsigned checksum.
#   packaging/rclone/check-upstream.sh [--bump]
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=versions.env
. "$HERE/versions.env"
latest=$(curl -fsSL "https://api.github.com/repos/rclone/rclone/releases/latest" \
    | sed -n 's/.*"tag_name": *"v\{0,1\}\([0-9][^"]*\)".*/\1/p' | head -1)
[ -n "$latest" ] || { echo "rclone: latest release not found" >&2; exit 2; }
if [ "$latest" = "$RCLONE_VERSION" ]; then
    echo "rclone: $RCLONE_VERSION (latest)"
    exit 0
fi
# only forward (a withdrawn release never takes the pin back)
newest=$(printf '%s\n%s\n' "$RCLONE_VERSION" "$latest" | sort -V | tail -1)
[ "$newest" = "$latest" ] || { echo "rclone: pinned $RCLONE_VERSION is newer than upstream's latest $latest"; exit 0; }
if [ "${1:-}" != --bump ]; then
    echo "rclone: pinned $RCLONE_VERSION, latest $latest (run check-upstream.sh --bump)"
    exit 1
fi
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
curl -fsSL --retry 3 -o "$T/SHA256SUMS" "https://github.com/rclone/rclone/releases/download/v$latest/SHA256SUMS"
gpg --batch -q --dearmor <"$HERE/rclone-release-key.asc" >"$T/key.gpg"
gpgv --status-fd 1 --keyring "$T/key.gpg" "$T/SHA256SUMS" >"$T/status" 2>/dev/null ||
    { echo "rclone $latest: SHA256SUMS is not signed by the pinned key" >&2; exit 1; }
# VALIDSIG <signing key> … <primary key>: the primary is the pinned one
grep -qE "^\[GNUPG:\] VALIDSIG .* $RCLONE_KEY\$" "$T/status" ||
    { echo "rclone $latest: signed by another key" >&2; exit 1; }
# the signed text only (gpgv checked the clear-signed part)
sum() { sed -n '/^-----BEGIN PGP SIGNED MESSAGE-----$/,/^-----BEGIN PGP SIGNATURE-----$/p' "$T/SHA256SUMS" |
    awk -v f="rclone-v$latest-linux-$1.deb" '$2 == f { print $1 }'; }
amd64=$(sum amd64)
arm64=$(sum arm64)
[[ $amd64 =~ ^[0-9a-f]{64}$ && $arm64 =~ ^[0-9a-f]{64}$ ]] || { echo "rclone $latest: no .deb checksums" >&2; exit 1; }
sed -i -e "s/^RCLONE_VERSION=.*/RCLONE_VERSION=$latest/" \
    -e "s/^RCLONE_SHA256_AMD64=.*/RCLONE_SHA256_AMD64=$amd64/" \
    -e "s/^RCLONE_SHA256_ARM64=.*/RCLONE_SHA256_ARM64=$arm64/" \
    -e "s/^# Checked on .*: v.* is the latest release$/# Checked on $(date -u +%F): v$latest is the latest release/" \
    -e "s|^# (https://github.com/rclone/rclone/releases/tag/v.*), SHA256SUMS signed by$|# (https://github.com/rclone/rclone/releases/tag/v$latest), SHA256SUMS signed by|" \
    "$HERE/versions.env"
echo "rclone: bumped $RCLONE_VERSION -> $latest"
