#!/usr/bin/env bash
# Build the rynas Debian package (amd64, Debian 13 trixie).
#
#   packaging/build-deb.sh [--build-ui] [--no-docker]
#
# Steps: (optionally) build the web UI with trunk on the host, then inside a Debian 13
# container: cargo build --release of rynasd, rynas-web, rynas-files-worker and rynas-backup-worker for x86-64-v2, stage the UI with
# precompressed .br/.gz siblings, generate the DEP-5 copyright file, run cargo deb.
# Output: target/debian/rynas_<version>-1_amd64.deb and the optional Photos plugin,
# target/debian/rynas-photos_<version>-1_amd64.deb (D-PH-PKG) and Surveillance plugin,
# target/debian/rynas-surveillance_<version>-1_amd64.deb (D-SV-PKG), which depend on rynas of
# the same version.
#
# The container build matters: the host may have a newer glibc than trixie, and
# dpkg-shlibdeps (for the $auto dependencies) exists only on Debian.
# --no-docker runs the in-container part directly (when already on Debian 13).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

IMAGE=${RYNAS_BUILDER_IMAGE:-rynas-deb-builder:trixie}
RUST_IMAGE=${RUST_IMAGE:-rust:1.98-trixie}
CARGO_DEB_VERSION=${CARGO_DEB_VERSION:-3.8.0}
BUILD_UI=0
DOCKER=1
INSIDE=0
for a in "$@"; do
    case "$a" in
        --build-ui) BUILD_UI=1 ;;
        --no-docker) DOCKER=0 ;;
        --inside) DOCKER=0; INSIDE=1 ;;
        -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
        *) echo "unknown option: $a" >&2; exit 2 ;;
    esac
done

UI_DIST=crates/rynas-ui/dist
# the Photos plugin's interface (crates/rynas-photos-ui): its own wasm, in its own package
PHOTOS_UI_DIST=crates/rynas-photos-ui/dist
# and the Surveillance plugin's (crates/rynas-surveillance-ui)
SURV_UI_DIST=crates/rynas-surveillance-ui/dist
if [ "$BUILD_UI" = 1 ]; then
    (cd crates/rynas-ui && trunk build --release)
    (cd crates/rynas-photos-ui && trunk build --release)
    (cd crates/rynas-surveillance-ui && trunk build --release)
fi
if [ ! -f "$PHOTOS_UI_DIST/entry.txt" ]; then
    echo "no built Photos interface in $PHOTOS_UI_DIST: run with --build-ui (needs trunk)" >&2
    exit 1
fi
if [ ! -f "$SURV_UI_DIST/entry.txt" ]; then
    echo "no built Surveillance interface in $SURV_UI_DIST: run with --build-ui (needs trunk)" >&2
    exit 1
fi
if [ ! -f "$UI_DIST/index.html" ] || ! ls "$UI_DIST"/*.wasm >/dev/null 2>&1; then
    echo "no built UI in $UI_DIST: run with --build-ui (needs trunk)" >&2
    exit 1
fi

# the Photos plugin's places for offline reverse geocoding (GeoNames cities500 and the names in
# the interface's languages, CC BY 4.0; tools/geo/build_places.py), on the host (the container
# has no Python); without the network the package goes without them (photos then keep their
# coordinates and get no place names)
if [ "$INSIDE" = 0 ]; then
    mkdir -p "$ROOT/target/geo"
    if ! python3 -I tools/geo/build_places.py "$ROOT/target/geo/places.bin" "$ROOT/target/geo"; then
        echo "warning: no GeoNames data: rynas-photos goes without place names" >&2
        rm -f "$ROOT/target/geo/places.bin"
    fi
fi

if [ "$DOCKER" = 1 ]; then
    docker build -q -t "$IMAGE" \
        --build-arg RUST_IMAGE="$RUST_IMAGE" --build-arg CARGO_DEB_VERSION="$CARGO_DEB_VERSION" \
        -f packaging/deb/builder.Dockerfile packaging/deb >/dev/null
    mkdir -p "$HOME/.cargo/registry" target/deb-build
    # same uid as the caller: no root-owned files in target/; the host cargo registry is
    # reused as download cache
    exec docker run --rm --user "$(id -u):$(id -g)" \
        -e HOME=/tmp -e CARGO_HOME=/tmp/cargo -e PATH=/usr/local/cargo/bin:/usr/bin:/bin \
        ${CARGO_BUILD_JOBS:+-e CARGO_BUILD_JOBS="$CARGO_BUILD_JOBS"} \
        -v "$HOME/.cargo/registry:/tmp/cargo/registry" \
        -v "$ROOT:/src" -w /src \
        "$IMAGE" packaging/build-deb.sh --inside
fi

# ---- inside Debian 13 ----
# reproducible timestamps (cargo-deb honors SOURCE_DATE_EPOCH)
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || date +%s)}
# own target dir: binaries built against trixie's glibc never mix with host builds
export CARGO_TARGET_DIR="$ROOT/target/deb-build"
# NAS CPUs (Celeron J4125 and up) all have x86-64-v2; set here only, not globally
export RUSTFLAGS="-C target-cpu=x86-64-v2 --remap-path-prefix=$ROOT=/build/rynas"

cargo build --release --locked -p rynasd -p rynas-web -p rynas-photos -p rynas-surveillance
# the file manager worker: a crate with its own lock file (crates/rynas-files-worker)
cargo build --release --locked --manifest-path crates/rynas-files-worker/Cargo.toml
# the backup worker: rustic_core and its backends, a crate with its own lock file
# (crates/rynas-backup-worker, D-BACKUP; needs Rust 1.91)
cargo build --release --locked --manifest-path crates/rynas-backup-worker/Cargo.toml
# the release profile strips symbols; drop the compiler version notes too (lintian)
for b in rynasd rynasctl rynas-btrbk-filter rynas-rsync-helper rynas-web rynas-files-worker rynas-backup-worker rynas-photosd rynas-surveillanced; do
    objcopy --remove-section=.comment "$CARGO_TARGET_DIR/release/$b"
done

if [ -d "$UI_DIST/.stage" ]; then
    echo "trunk is writing $UI_DIST right now (.stage exists): retry when it has finished" >&2
    exit 1
fi
STAGE="$ROOT/target/deb-stage"
rm -rf "$STAGE"
mkdir -p "$STAGE/ui"
# the UI without license texts (they are in the copyright file) and trunk's lock file
(cd "$UI_DIST" && find . -type f ! -path '*/.*' ! -name '*-LICENSE.txt' ! -name '*-OFL.txt' -print0 \
    | xargs -0 cp --parents -t "$STAGE/ui")
# every file index.html refers to must be there (trunk may be rewriting dist right now)
for ref in $(grep -oE '/[A-Za-z0-9_./-]+\.(wasm|js|css|svg|woff2)' "$STAGE/ui/index.html" | sort -u); do
    [ -f "$STAGE/ui$ref" ] || { echo "UI incomplete: index.html refers to missing $ref" >&2; exit 1; }
done
# precompressed siblings, served as is by rynas-web (index.html is rendered per request)
precompress() {
    find "$1" -type f \( -name '*.wasm' -o -name '*.js' -o -name '*.mjs' -o -name '*.css' -o -name '*.svg' -o -name '*.json' -o -name '*.txt' \) \
        -print0 | while IFS= read -r -d '' f; do
            brotli -q 11 -k -f "$f"
            gzip -9 -n -k -f "$f"
            # keep the compressed files only when they save something
            [ "$(stat -c %s "$f.br")" -lt "$(stat -c %s "$f")" ] || rm -f "$f.br"
            [ "$(stat -c %s "$f.gz")" -lt "$(stat -c %s "$f")" ] || rm -f "$f.gz"
        done
    find "$1" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
}
precompress "$STAGE/ui"
# the Photos interface: the entry module, the wasm loader and module, the stylesheet (not
# trunk's page nor its notes); every name has a content hash
PHOTOS_ENTRY=$(cat "$PHOTOS_UI_DIST/entry.txt")
mkdir -p "$STAGE/photos-ui"
(cd "$PHOTOS_UI_DIST" && find . -maxdepth 1 -type f \( -name '*.js' -o -name '*.wasm' -o -name '*.css' \) -print0 | xargs -0 cp -t "$STAGE/photos-ui")
# the map's renderer, style, glyphs and sprites (vendored, tools/map/vendor.sh)
cp -r "$PHOTOS_UI_DIST/map" "$STAGE/photos-ui/map"
[ -f "$STAGE/photos-ui/$PHOTOS_ENTRY" ] || { echo "Photos interface incomplete: no $PHOTOS_ENTRY" >&2; exit 1; }
precompress "$STAGE/photos-ui"
# the Surveillance interface, the same way (no extra folders)
SURV_ENTRY=$(cat "$SURV_UI_DIST/entry.txt")
mkdir -p "$STAGE/surveillance-ui"
(cd "$SURV_UI_DIST" && find . -maxdepth 1 -type f \( -name '*.js' -o -name '*.wasm' -o -name '*.css' \) -print0 | xargs -0 cp -t "$STAGE/surveillance-ui")
[ -f "$STAGE/surveillance-ui/$SURV_ENTRY" ] || { echo "Surveillance interface incomplete: no $SURV_ENTRY" >&2; exit 1; }
precompress "$STAGE/surveillance-ui"

# the places file made before the container (below)
cp "$ROOT/target/geo/places.bin" "$STAGE/places.bin" 2>/dev/null || : > "$STAGE/places.bin"

# DEP-5 copyright: header and short licenses + full AGPL-3.0 and OFL-1.1 texts
fmt_license() { sed -e 's/[[:space:]]*$//' -e 's/^$/./' -e 's/^/ /' "$1"; }
{
    cat packaging/deb/copyright.in
    echo
    echo "License: AGPL-3.0+"
    fmt_license LICENSE
    echo
    echo "License: OFL-1.1"
    # the OFL text without the copyright line of one font
    tail -n +3 crates/rynas-ui/assets/fonts/Inter-LICENSE.txt > "$STAGE/ofl.txt"
    sed -i '/./,$!d' "$STAGE/ofl.txt"
    fmt_license "$STAGE/ofl.txt"
} > "$STAGE/copyright"
rm -f "$STAGE/ofl.txt"

# the Debian changelog: an entry for this version (its notes are the GitHub release's) on top
# of the hand-written history, so apt and the Updates page show the version being installed
CHANGELOG_VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
{
    printf 'rynas (%s-1) trixie; urgency=medium\n\n' "$CHANGELOG_VERSION"
    printf '  * Version %s: see the release notes at\n' "$CHANGELOG_VERSION"
    printf '    https://github.com/rylos/rynas/releases/tag/v%s\n\n' "$CHANGELOG_VERSION"
    printf ' -- Marco Ziliani <508111+rylos@users.noreply.github.com>  %s\n\n' "$(date -u -R -d "@$SOURCE_DATE_EPOCH")"
    cat packaging/deb/changelog
} > "$STAGE/changelog"
# binaries are already stripped by the release profile
mkdir -p "$ROOT/target/debian"
cargo deb -p rynas-web --no-build --no-strip -o "$ROOT/target/debian/"
# the Photos plugin's manifest with the package version (GET /api/v1/plugins shows it)
VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
{ cat packaging/photos/manifest.toml; echo "version = \"$VERSION\""; echo "ui = \"$PHOTOS_ENTRY\""; } > "$STAGE/photos-manifest.toml"
{ cat packaging/surveillance/manifest.toml; echo "version = \"$VERSION\""; echo "ui = \"$SURV_ENTRY\""; } > "$STAGE/surveillance-manifest.toml"
# a plugin package: same version as rynas, and only with it (cargo-deb cannot write that
# dependency, so it is set in the built package's control file)
plugin_deb() {
    local pkg=$1 deb deb_version fix
    cargo deb -p "$pkg" --no-build --no-strip -o "$ROOT/target/debian/"
    deb=$(ls -t "$ROOT"/target/debian/"$pkg"_*_amd64.deb | head -1)
    deb_version=$(dpkg-deb -f "$deb" Version)
    fix="$ROOT/target/deb-$pkg-fix"
    rm -rf "$fix"
    dpkg-deb -R "$deb" "$fix"
    sed -i -E "s/^(Depends: .*)\brynas(,|$)/\1rynas (= $deb_version)\2/" "$fix/DEBIAN/control"
    grep -q "rynas (= $deb_version)" "$fix/DEBIAN/control" || { echo "$pkg: Depends not set" >&2; exit 1; }
    dpkg-deb --root-owner-group -Zxz -b "$fix" "$deb" >/dev/null
    rm -rf "$fix"
}
plugin_deb rynas-photos
plugin_deb rynas-surveillance
ls -l "$ROOT"/target/debian/*.deb
