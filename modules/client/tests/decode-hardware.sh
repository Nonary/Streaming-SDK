#!/bin/sh
# Opt-in on a Mac with VideoToolbox or a Linux machine with VA-API.
# Pass a standalone SDK player and, optionally, a Linux render device.
set -eu
if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    echo "usage: sh $0 PLAYER [RENDER_DEVICE]" >&2
    exit 2
fi
player=$1
fixture=$(cd "$(dirname "$0")/../../.." && pwd)/runtime/assets/sweep-720p.h264au
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOME="$work" XDG_CONFIG_HOME="$work/config" SDL_VIDEODRIVER=dummy SDL_AUDIODRIVER=dummy
case $(uname -s) in
    Darwin) backend=VideoToolbox; [ "$#" -eq 1 ] || exit 2; set -- ;;
    Linux) backend=VA-API; if [ "$#" -eq 2 ]; then set -- "--vaapi=$2"; else set --; fi ;;
    *) echo "This test needs macOS or Linux" >&2; exit 2 ;;
esac
decode() {
    "$player" video-fixture "$fixture" --profile=h264 --mode=1280x720x60 "$@"
}
decode --decoder=software > "$work/software"
decode --decoder=hardware "$@" > "$work/hardware"
grep -F "[decode] $backend device opened" "$work/hardware"
grep -F '[decode] hardware frame verified and downloaded' "$work/hardware"
grep -F 'output frame leases acquired 60, released 60' "$work/hardware"
for mode in software hardware; do
    grep -F 'video totals: access units 60, decoded 60, submitted 60' "$work/$mode"
    grep '^canonical planar SHA-256:' "$work/$mode" > "$work/$mode.hash"
done
cmp "$work/software.hash" "$work/hardware.hash"
cat "$work/hardware.hash"
