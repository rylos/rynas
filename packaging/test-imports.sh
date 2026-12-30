#!/usr/bin/env bash
# Importing disks of other systems for real (issue #148), on loop files, in a throw-away
# privileged Debian 13 container. Never touches a real disk: rynasd sees loop devices as disks
# only with the test flag --storage-loop-disks, and this script names only the loop devices of
# its own files, its array (rytestimp) and its volume group (rytestvg).
#
#   packaging/test-imports.sh [--no-build]
#
# ext4 (left with a dirty journal), XFS, btrfs and an ext4 on LVM on RAID1: found, imported
# read-only, the files read, and the disk images compared byte by byte before and after
# (nothing at all may be written); then made writable, removed, imported again, the refusals,
# a disk that went away, a file system that cannot be mounted.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
IMAGE=rynas-test-imports:trixie
NAME=rynas-test-imports-$$
BIN=$ROOT/target/deb-build/debug

if [ "${1:-}" != "--inside" ] && [ "${1:-}" != "--cleanup" ]; then
    if [ "${1:-}" != "--no-build" ]; then
        docker build -q -t rynas-deb-builder:trixie --build-arg RUST_IMAGE=rust:1.99-trixie \
            -f "$ROOT/packaging/deb/builder.Dockerfile" "$ROOT/packaging/deb" >/dev/null
        mkdir -p "$ROOT/target/deb-build"
        docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp -e CARGO_HOME=/tmp/cargo \
            -e PATH=/usr/local/cargo/bin:/usr/bin:/bin -e CARGO_TARGET_DIR=/src/target/deb-build \
            -v "$HOME/.cargo/registry:/tmp/cargo/registry" -v "$ROOT:/src" -w /src \
            rynas-deb-builder:trixie cargo build --locked -p rynasd -p rynas-web
    fi
    docker build -q -t "$IMAGE" - >/dev/null <<'DOCKERFILE'
FROM debian:trixie
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      mdadm lvm2 cryptsetup-bin systemd-cryptsetup btrfs-progs gdisk util-linux e2fsprogs xfsprogs \
      udev curl jq ca-certificates \
 && rm -rf /var/lib/apt/lists/*
DOCKERFILE
    # files are copied, not bind-mounted: `btrfs filesystem show --mounted` gives up on
    # read-only bind mounts of files from a btrfs host
    docker run -d --name "$NAME" --privileged -v /dev:/dev --tmpfs /run --tmpfs /tmp \
        -v /run/udev:/run/udev:ro -v /run/mdadm:/run/mdadm --ipc host \
        "$IMAGE" sleep infinity >/dev/null
    docker exec "$NAME" mkdir -p /opt/rynas
    docker cp -q "$BIN/rynasd" "$NAME:/opt/rynas/rynasd"
    docker cp -q "$BIN/rynas-web" "$NAME:/opt/rynas/rynas-web"
    docker cp -q "$ROOT/packaging" "$NAME:/opt/rynas/packaging"
    # whatever happens: arrays stopped, mappings closed, loop devices detached
    trap 'docker exec "$NAME" bash /opt/rynas/packaging/test-imports.sh --cleanup >/dev/null 2>&1 || true; docker rm -f "$NAME" >/dev/null' EXIT
    docker exec -i -e HOLD="${HOLD:-}" "$NAME" bash /opt/rynas/packaging/test-imports.sh --inside
    exit
fi

# ---------------------------------------------------------------- inside the container
LOOPS=/var/tmp/rynas-import-loops

cleanup() {
    for m in oldext oldxfs oldbtrfs oldraid broken; do umount -q "/mnt/$m" 2>/dev/null || true; done
    umount -q /tmp/w 2>/dev/null || true
    vgchange -an rytestvg >/dev/null 2>&1 || true
    # only arrays made of the loop devices of our files
    for dev in $(losetup -a | grep "$LOOPS/" | cut -d: -f1); do
        for md in $(lsblk -nr -o NAME,TYPE "$dev" | awk '$2=="raid1"{print $1}' | sort -u); do
            mdadm --stop "/dev/$md" 2>/dev/null || true
        done
    done
    for dev in $(losetup -a | grep "$LOOPS/" | cut -d: -f1); do losetup -d "$dev" 2>/dev/null || true; done
}
if [ "${1:-}" = "--cleanup" ]; then
    pkill -f /usr/libexec/rynas/rynas || true
    cleanup
    exit 0
fi

step() { printf '\n=== %s\n' "$*"; }
fail() {
    echo "FAIL: $*" >&2
    tail -30 /var/log/rynasd.log >&2 || true
    # debugging: HOLD=1 keeps the container (and the devices) for docker exec
    [ -n "${HOLD:-}" ] && sleep 900
    exit 1
}
trap cleanup EXIT

step "disks of another system"
mkdir -p "$LOOPS" /tmp/w
declare -A L
for n in 0 1 2 3 4 5; do
    rm -f "$LOOPS/d$n.img"
    truncate -s 512M "$LOOPS/d$n.img"
    dev=$(losetup -f --show "$LOOPS/d$n.img")
    L[$n]=${dev#/dev/}
done
fill() { mkdir /tmp/w/photos /tmp/w/.hidden; echo "from $1" >/tmp/w/photos/a.txt; chown -R 1026:100 /tmp/w/photos; sync; }
mkfs.ext4 -q -L "Old Ext" "/dev/${L[0]}"
mount "/dev/${L[0]}" /tmp/w; fill ext4
# as after a power cut: the image copied while mounted, its journal still to be replayed
touch /tmp/w/photos/late; sync -f /tmp/w
cp "$LOOPS/d0.img" "$LOOPS/dirty.img"
umount /tmp/w; losetup -d "/dev/${L[0]}"; mv "$LOOPS/dirty.img" "$LOOPS/d0.img"
dev=$(losetup -f --show "$LOOPS/d0.img"); L[0]=${dev#/dev/}
dumpe2fs -h "/dev/${L[0]}" 2>/dev/null | grep -q needs_recovery || fail "the journal is not dirty"
mkfs.xfs -q -L oldxfs "/dev/${L[1]}"; mount "/dev/${L[1]}" /tmp/w; fill xfs; umount /tmp/w
mkfs.btrfs -q -L oldbtrfs "/dev/${L[2]}"; mount "/dev/${L[2]}" /tmp/w; fill btrfs; umount /tmp/w
mdadm --create /dev/md/rytestimp --run --quiet --homehost=other --level=1 --raid-devices=2 --metadata=1.2 "/dev/${L[3]}" "/dev/${L[4]}"
mdadm --wait /dev/md/rytestimp || true
pvcreate -q /dev/md/rytestimp; vgcreate -q rytestvg /dev/md/rytestimp; lvcreate -q -Zn -Wn -l 100%FREE -n data rytestvg
vgmknodes; mkfs.ext4 -q -L oldraid /dev/mapper/rytestvg-data
mount /dev/mapper/rytestvg-data /tmp/w; fill raid; umount /tmp/w
vgchange -q -an rytestvg; mdadm --stop /dev/md/rytestimp
mkfs.ext4 -q -L broken "/dev/${L[5]}"
sync
sums() { sync; for n in "$@"; do sha256sum "$LOOPS/d$n.img"; done; }
BEFORE=$(sums 0 1 2 3 4)
# the file systems are known from udev: let it read the finished disks
for n in 0 1 2 3 4 5; do echo change >"/sys/class/block/${L[$n]}/uevent"; done; sleep 2

step "rynasd and rynas-web (root, no systemd)"
install -d /usr/libexec/rynas /var/lib/rynas /run/rynas /etc/mdadm
install -m 755 /opt/rynas/rynasd /opt/rynas/rynas-web /usr/libexec/rynas/
touch /etc/fstab /etc/crypttab
# rynasd asks the system who is an administrator
groupadd -f rynas-admin; useradd -M -G rynas-admin admin1
HASH=$(printf 'Adm1n-test-pw\n' | /usr/libexec/rynas/rynas-web hash-password)
printf '[[user]]\nname = "admin1"\nhash = "%s"\ngroups = ["rynas-admin"]\n' "$HASH" >/etc/rynas-users.toml
/usr/libexec/rynas/rynasd --socket /run/rynas/rynasd.sock --state-dir /var/lib/rynas \
    --storage-loop-disks >/var/log/rynasd.log 2>&1 &
for _ in $(seq 50); do [ -S /run/rynas/rynasd.sock ] && break; sleep 0.1; done
/usr/libexec/rynas/rynas-web --listen 127.0.0.1:8080 --rynasd-socket /run/rynas/rynasd.sock \
    --users-file /etc/rynas-users.toml >/var/log/rynas-web.log 2>&1 &
for _ in $(seq 50); do curl -s -o /dev/null http://127.0.0.1:8080/ && break; sleep 0.1; done

B=http://127.0.0.1:8080/api/v1
curl -s -c /tmp/jar -H 'Content-Type: application/json' -o /tmp/session.json \
    -d '{"username":"admin1","password":"Adm1n-test-pw"}' "$B/auth/login"
CSRF=$(jq -r .csrf_token /tmp/session.json)
[ -n "$CSRF" ] && [ "$CSRF" != null ] || fail "login: $(cat /tmp/session.json)"
echo "logged in as admin1"

# api METHOD PATH [JSON] -> body in $BODY, HTTP status in $CODE
api() {
    local out
    out=$(curl -s -b /tmp/jar -H "X-CSRF-Token: $CSRF" -H 'Content-Type: application/json' \
        -X "$1" ${3:+-d "$3"} -w '\n%{http_code}' "$B$2")
    CODE=${out##*$'\n'}
    BODY=${out%$'\n'*}
}
expect() { [ "$CODE" = "$1" ] || fail "$2: HTTP $CODE $BODY"; }
wait_task() {
    local id=$1 st=""
    for _ in $(seq 900); do
        api GET "/tasks/$id"
        st=$(echo "$BODY" | jq -r .status)
        case $st in ok|error|cancelled) break ;; esac
        sleep 0.2
    done
    TASK_STATUS=$st
    TASK_ERROR=$(echo "$BODY" | jq -r '.error // ""')
    curl -s -b /tmp/jar "$B/tasks/$id/log" >/tmp/task.log
    sed 's/^/    | /' /tmp/task.log
}
# run METHOD PATH JSON EXPECTED_TASK_STATUS
run() {
    api "$1" "$2" "${3:-}"
    expect 202 "$1 $2"
    wait_task "$(echo "$BODY" | jq -r .task_id)"
    [ "$TASK_STATUS" = "$4" ] || fail "$1 $2: task $TASK_STATUS $TASK_ERROR"
}
mdwait() { mdadm --wait "$1" >/dev/null 2>&1 || true; }

uuid_of() { echo "$BODY" | jq -r --arg d "$1" '.candidates[] | select(.disks == [$d]) | .fs_uuid'; }
imp() { run POST /storage/imports "{\"fs_uuid\":\"$1\",\"name\":\"$2\"${3:-}}" "${4:-ok}"; }

step "what is offered"
api GET /storage/imports; expect 200 "imports"; echo "$BODY" | jq -c '.candidates[], .arrays[]' | grep loop || true
U0=$(uuid_of "${L[0]}"); U1=$(uuid_of "${L[1]}"); U2=$(uuid_of "${L[2]}"); U5=$(uuid_of "${L[5]}")
[ -n "$U0" ] && [ -n "$U1" ] && [ -n "$U2" ] && [ -n "$U5" ] || fail "not all found: $BODY"
ARR=$(echo "$BODY" | jq -r --arg d "${L[3]}" '.arrays[] | select(.disks | index($d)) | .uuid')
[ -n "$ARR" ] || fail "array not found"

step "imported read-only"
imp "$U0" oldext; imp "$U1" oldxfs; imp "$U2" oldbtrfs
for m in oldext oldxfs oldbtrfs; do
    findmnt -n -o SOURCE,FSTYPE,OPTIONS "/mnt/$m"
    grep -q '^from' "/mnt/$m/photos/a.txt" || fail "$m not readable"
    touch "/mnt/$m/photos/x" 2>/dev/null && fail "$m is writable"
done
grep /mnt/ /etc/fstab

step "array opened read-only, LVM on it imported"
run POST "/storage/imports/arrays/$ARR/open" "" ok
grep -A1 '^md' /proc/mdstat | grep -B1 -A1 "${L[3]}" || true
api GET /storage/imports; expect 200 "imports"
U3=$(echo "$BODY" | jq -r '.candidates[] | select(.label == "oldraid") | .fs_uuid')
[ -n "$U3" ] || fail "nothing found on the array: $BODY"
api POST /storage/imports "{\"fs_uuid\":\"$U3\",\"name\":\"oldraid\",\"read_only\":false}"; expect 400 "writable on an array"
imp "$U3" oldraid
grep -q 'from raid' /mnt/oldraid/photos/a.txt || fail "raid not readable"
grep "ARRAY UUID=$ARR" /etc/mdadm/mdadm.conf || fail "mdadm.conf"
api PUT /storage/imports/oldraid '{"read_only":false}'; expect 400 "array made writable"

step "folders, a share, refusals"
api GET /storage/imports/oldext/folders; expect 200 "folders"; echo "$BODY"
[ "$BODY" = '["photos"]' ] || fail "folders"
api POST /storage/imports "{\"fs_uuid\":\"$U5\",\"name\":\"oldext\"}"; expect 409 "name taken"
api POST /storage/imports "{\"fs_uuid\":\"$U5\",\"name\":\"../etc\"}"; expect 400 "bad name"
api POST /storage/imports "{\"fs_uuid\":\"$U0\",\"name\":\"again\"}"; expect 404 "imported twice"

step "removed: not one byte changed on the disks"
for m in oldraid oldbtrfs oldxfs oldext; do run DELETE "/storage/imports/$m" "" ok; [ -e "/mnt/$m" ] && fail "/mnt/$m left"; done
grep -q /mnt/ /etc/fstab && fail "fstab left"
vgchange -q -an rytestvg; for md in $(lsblk -nr -o NAME,TYPE "/dev/${L[3]}" | awk '$2=="raid1"{print $1}'); do mdadm --stop "/dev/$md"; done
AFTER=$(sums 0 1 2 3 4)
[ "$BEFORE" = "$AFTER" ] || fail "a disk changed: $BEFORE / $AFTER"
echo "$AFTER"

step "writable, back to read-only"
imp "$U1" oldxfs ',"read_only":false'
touch /mnt/oldxfs/photos/new || fail "not writable"
[ "$(stat -c %u /mnt/oldxfs/photos/a.txt)" = 1026 ] || fail "owner changed"
run PUT /storage/imports/oldxfs '{"read_only":true}' ok
touch /mnt/oldxfs/photos/x 2>/dev/null && fail "still writable"
exec 9<>/dev/null; cd /mnt/oldxfs; run PUT /storage/imports/oldxfs '{"read_only":false}' error; echo "busy: $TASK_ERROR"; cd /
findmnt -n /mnt/oldxfs >/dev/null || fail "a refused change unmounted it"

step "the disk goes away and comes back"
umount /mnt/oldxfs
[ "$(stat -c '%a %u' /mnt/oldxfs)" = "0 0" ] || fail "the folder below is open"
api GET /storage/imports; echo "$BODY" | jq -c '.imports[]'
run POST /storage/imports/oldxfs/mount "" ok
run DELETE /storage/imports/oldxfs "" ok

step "a file system that cannot be mounted leaves nothing"
dd if=/dev/urandom of="/dev/${L[5]}" bs=4096 seek=1 count=60 conv=notrunc status=none
imp "$U5" broken "" error; echo "error: $TASK_ERROR"
grep -q /mnt/ /etc/fstab && fail "fstab left"; [ -e /mnt/broken ] && fail "folder left"

step "all good"
