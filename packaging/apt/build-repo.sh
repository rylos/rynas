#!/bin/bash
# Builds the signed apt repository of the releases into $1, to be uploaded as the assets of
# the fixed release "apt" (packaging/apt/rynas.sources):
#   Packages, Packages.gz, Packages.xz   the packages of the last $KEEP releases vX.Y.Z
#   Release, Release.gpg, InRelease     signed with the synodeb archive key
# A flat repository: apt reads https://github.com/rylos/rynas/releases/download/apt/InRelease
# and each Filename is relative to .../releases/download/, so it points at the .deb of its
# own release (v0.9.70/rynas_0.9.70-1_amd64.deb). Nothing is copied: no GitHub Pages, no
# branch growing with every release, only five small files replaced at each release.
# Packages: the NAS ones (rynas, rynas-photos) and the PC agent (rynas-agent, amd64, arm64),
# checked against their release's SHA256SUMS; upstream rclone (packaging/rclone, amd64 and
# arm64) from the fixed release rclone-v<version>, checked against the pinned checksums of
# packaging/rclone/versions.env (release.yml puts it there first).
# The signing key must be in $GNUPGHOME; GH_TOKEN for gh.
set -euo pipefail
OUT=${1:?usage: build-repo.sh <output dir>}
REPO=${GITHUB_REPOSITORY:-rylos/rynas}
KEEP=${KEEP:-3}
KEY=CEE2A6FA9657FB3CBD61EA074200ADB5550E6DEE
HERE=$(cd "$(dirname "$0")" && pwd)

gpg --batch -q --list-secret-keys "$KEY" >/dev/null || { echo "signing key $KEY not found" >&2; exit 1; }
# the key signing is the one the package installs
[ "$(gpg --batch -q --export "$KEY" | sha256sum)" = "$(gpg --batch -q --dearmor <"$HERE/rynas-archive-keyring.asc" | sha256sum)" ] ||
    { echo "the signing key is not packaging/apt/rynas-archive-keyring.asc" >&2; exit 1; }

# the newest releases vX.Y.Z (no drafts or pre-releases), newest first
mapfile -t TAGS < <(gh release list --repo "$REPO" --limit 50 --exclude-drafts --exclude-pre-releases --json tagName,createdAt \
    --jq 'sort_by(.createdAt) | reverse | .[].tagName' | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | head -n "$KEEP")
[ "${#TAGS[@]}" -gt 0 ] || { echo "no release found" >&2; exit 1; }

rm -rf "$OUT"
mkdir -p "$OUT"
DL=$(mktemp -d)
trap 'rm -rf "$DL"' EXIT
for tag in "${TAGS[@]}"; do
    gh release download "$tag" --repo "$REPO" -D "$DL/$tag" -p SHA256SUMS -p 'rynas_*_amd64.deb' -p 'rynas-photos_*_amd64.deb' -p 'rynas-surveillance_*_amd64.deb' -p 'rynas-agent_*.deb'
    (cd "$DL/$tag" && grep -E '  (rynas|rynas-photos|rynas-surveillance|rynas-agent)_[^ ]+\.deb$' SHA256SUMS | sha256sum -c --quiet - && rm SHA256SUMS)
    echo "added $tag: $(cd "$DL/$tag" && echo *.deb)"
done

# upstream rclone, unchanged: the pinned version only, never what else the release holds
# shellcheck source=../rclone/versions.env
. "$HERE/../rclone/versions.env"
RTAG=rclone-v$RCLONE_VERSION
gh release download "$RTAG" --repo "$REPO" -D "$DL/$RTAG" \
    -p "rclone-v$RCLONE_VERSION-linux-amd64.deb" -p "rclone-v$RCLONE_VERSION-linux-arm64.deb"
(cd "$DL/$RTAG" && printf '%s  %s\n' \
    "$RCLONE_SHA256_AMD64" "rclone-v$RCLONE_VERSION-linux-amd64.deb" \
    "$RCLONE_SHA256_ARM64" "rclone-v$RCLONE_VERSION-linux-arm64.deb" | sha256sum -c --quiet -)
echo "added $RTAG: $(cd "$DL/$RTAG" && echo *.deb)"

# Filename: <tag>/<file>, relative to .../releases/download/
(cd "$DL" && for tag in "${TAGS[@]}" "$RTAG"; do apt-ftparchive packages "$tag"; done) >"$OUT/Packages"
grep -q '^Filename: v[0-9.]*/rynas_' "$OUT/Packages" || { echo "no rynas package in Packages" >&2; exit 1; }
grep -q "^Filename: $RTAG/rclone-v$RCLONE_VERSION-linux-amd64.deb\$" "$OUT/Packages" || { echo "no rclone package in Packages" >&2; exit 1; }
gzip -9nk "$OUT/Packages"
xz -k "$OUT/Packages"
# Suite and Codename "apt": a flat repository's are its directory, or apt warns
(cd "$OUT" && apt-ftparchive -o APT::FTPArchive::Release::Origin=rynas -o APT::FTPArchive::Release::Label=rynas \
    -o APT::FTPArchive::Release::Suite=apt -o APT::FTPArchive::Release::Codename=apt \
    -o "APT::FTPArchive::Release::Architectures=amd64 arm64" \
    -o "APT::FTPArchive::Release::Description=rynas: a NAS on Debian, managed from the browser" \
    release .) >"$DL/Release"
mv "$DL/Release" "$OUT/Release"
gpg --batch -q --yes --local-user "$KEY!" --clearsign -o "$OUT/InRelease" "$OUT/Release"
gpg --batch -q --yes --local-user "$KEY!" -abs -o "$OUT/Release.gpg" "$OUT/Release"
gpg --batch -q --verify "$OUT/InRelease"
ls -l "$OUT"
