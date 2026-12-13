#!/bin/bash
# Test RTSP streams for the fake cameras (fakecam.py): ffmpeg testsrc2 with a burned-in clock,
# H.264, 25 fps, GOP 2 s (a key frame every 50 frames, no scene cuts, no B-frames), served by
# fakecam.py's small RTSP relay (RTP over TCP interleaved, Digest bench / bench-pass).
#
#   tools/ui-audit/fakecam-rtsp.sh [rtsp_port]      (default 18554; Ctrl-C or SIGTERM stops all)
#
# Streams (every camera path of fakecam.py is an alias):
#   main 1280x720 2 Mb/s   /main  /videoMain  /Streaming/Channels/101
#   sub   640x360 512 kb/s /sub   /videoSub   /Streaming/Channels/102
#   main265 1280x720 H.265 /h265/main /Streaming/Channels/201   (only with FAKECAM_H265=1)
# The label reads "<stream> <wall clock of the frame> <stream time hh:mm:ss.mmm> #<frame>", so
# pre/post-roll boundaries of a recording can be checked frame by frame.
# FAKECAM_RTSP_DIR: folder for the SDP files and logs (default: a new temporary folder).
# FAKECAM_RTSP_ANON=1: no RTSP login. ffmpeg sends RTP to UDP ports rtsp_port+100.. on 127.0.0.1.
#
# Why a relay and not ffmpeg alone: ffmpeg's RTSP "listen" mode only *receives* a published
# stream; it cannot serve PLAY to clients. mediamtx would do it but is not packaged in Debian
# (nor installed here or on the build box) and the bench downloads nothing, so the relay
# (stdlib python, fan-out, one key frame interval cached for a quick start) stands in.
# It does not do RTP over UDP (461: clients must use TCP, which rynas uses anyway), multicast,
# audio, or authentication per path.
set -e
HERE=$(cd "$(dirname "$0")" && pwd)
PORT=${1:-18554}
DIR=${FAKECAM_RTSP_DIR:-$(mktemp -d -t fakecam-rtsp.XXXXXX)}
mkdir -p "$DIR"
command -v ffmpeg >/dev/null || { echo "fakecam-rtsp: ffmpeg not found" >&2; exit 1; }
U_MAIN=$((PORT + 100)); U_SUB=$((PORT + 102)); U_265=$((PORT + 104))
PIDS=()
cleanup() { [ ${#PIDS[@]} -gt 0 ] && kill "${PIDS[@]}" 2>/dev/null; wait 2>/dev/null; }
trap cleanup EXIT
trap 'exit 0' TERM INT

STREAMS=(--stream "main=$U_MAIN:$DIR/main.sdp" --stream "sub=$U_SUB:$DIR/sub.sdp")
[ -n "${FAKECAM_H265:-}" ] && STREAMS+=(--stream "main265=$U_265:$DIR/main265.sdp")
python3 -I "$HERE/fakecam.py" --rtsp-relay "$PORT" "${STREAMS[@]}" ${FAKECAM_RTSP_ANON:+--rtsp-anon} > "$DIR/relay.log" 2>&1 &
PIDS+=($!)
sleep 0.5

START=$(date +%s)
# feed <name> <WxH> <font size> <udp port> <codec args...>
feed() {
  local name=$1 size=$2 fs=$3 udp=$4; shift 4
  rm -f "$DIR/$name.sdp"
  ffmpeg -nostdin -hide_banner -loglevel error -re -f lavfi -i "testsrc2=size=$size:rate=25" \
    -vf "drawtext=text='$name %{pts\\:localtime\\:$START} %{pts\\:hms} #%{n}':fontsize=$fs:fontcolor=white:box=1:boxcolor=black@0.6:boxborderw=6:x=12:y=12" \
    -pix_fmt yuv420p "$@" -flags:v +global_header \
    -f rtp -sdp_file "$DIR/$name.sdp" "rtp://127.0.0.1:$udp?pkt_size=1316" > "$DIR/$name.log" 2>&1 &
  PIDS+=($!)
}
X264=(-c:v libx264 -preset veryfast -tune zerolatency -profile:v main -g 50 -keyint_min 50 -sc_threshold 0 -bf 0 -bsf:v dump_extra=freq=keyframe)
feed main 1280x720 36 "$U_MAIN" "${X264[@]}" -b:v 2M -maxrate 2M -bufsize 1M
feed sub 640x360 20 "$U_SUB" "${X264[@]}" -b:v 512k -maxrate 512k -bufsize 256k
if [ -n "${FAKECAM_H265:-}" ]; then
  feed main265 1280x720 36 "$U_265" -c:v libx265 -preset ultrafast -tune zerolatency -b:v 1500k \
    -x265-params "keyint=50:min-keyint=50:scenecut=0:bframes=0:repeat-headers=1:log-level=error"
fi
LOGIN="bench:bench-pass@"; [ -n "${FAKECAM_RTSP_ANON:-}" ] && LOGIN=
echo "fakecam-rtsp on rtsp://${LOGIN}127.0.0.1:$PORT/main and /sub${FAKECAM_H265:+ and /h265/main} (logs and SDP in $DIR)"
wait
