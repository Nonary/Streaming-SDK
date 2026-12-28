#!/bin/bash
# Use on an idle Mac. Send only synthetic gamepad input through the signed receiver.
set -euo pipefail
sdl=0
if [[ "${1:-}" == --sdl-hotplug ]]; then
    export SDK_TEST_HOTPLUG=1
    sdl=1
    shift
elif [[ "${1:-}" == --sdl ]]; then
    sdl=1
    shift
fi
[[ $# -le 1 ]] || { echo "Usage: bash test-profiles.sh [--sdl|--sdl-hotplug] [ABSOLUTE_PATH_TO_RECEIVER.app]" >&2; exit 2; }
src=$(cd "$(dirname "$0")" && pwd -P)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/sdk-gamepads.XXXXXXXX")
watcher=
cleanup() {
    if [[ -n "$watcher" ]]; then
        kill "$watcher" 2>/dev/null || true
        # A blocked macOS device open may not return even after SIGTERM.
        # Do not wait indefinitely on the error path.
        for _ in {1..20}; do
            kill -0 "$watcher" 2>/dev/null || { watcher=; break; }
            sleep 0.05
        done
        [[ -z "$watcher" ]] || kill -KILL "$watcher" 2>/dev/null || true
    fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT
if [[ $sdl == 1 ]]; then
    # SDL3 with support for the native Steam Controller (tested with 3.4.18).
    pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
    xcrun clang -Wall "$src/sdl-profiles.c" $(pkg-config --cflags --libs sdl3) -o "$tmp/observe"
else
    xcrun clang -Wall "$src/profiles.c" -framework IOKit -framework CoreFoundation -o "$tmp/observe"
fi
cargo build --locked --manifest-path "$src/../../../Cargo.toml" -p vibeshine-input-devices \
    --example usbip_profiles --message-format=json-render-diagnostics > "$tmp/build.jsonl"
example=$(python3 - "$tmp/build.jsonl" <<'PY'
import json, sys
with open(sys.argv[1]) as lines:
    for line in lines:
        msg = json.loads(line)
        if msg.get("executable") and msg["target"]["name"] == "usbip_profiles":
            print(msg["executable"])
            break
    else:
        sys.exit("No example binary found")
PY
)
(cd "$tmp" && exec ./observe) &
watcher=$!
sleep 1
kill -0 "$watcher"
if [[ $sdl == 1 ]]; then
    SDK_TEST_SDL_DIR="$tmp" "$example" "$@"
else
    SDK_TEST_HID_OUTPUT=1 "$example" "$@"
fi
result=0
wait "$watcher" || result=$?
watcher=
exit "$result"
