#!/usr/bin/env bash
# Run the presentation listener against a private socketpair compositor.
set -euo pipefail
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
xml="$repo/runtime/native/protocols/presentation-time.xml"
wayland-scanner client-header "$xml" "$scratch/presentation-time-client.h"
wayland-scanner server-header "$xml" "$scratch/presentation-time-server.h"
wayland-scanner private-code "$xml" "$scratch/presentation-time.c"
timing="$repo/runtime/native/protocols/commit-timing-v1.xml"
wayland-scanner client-header "$timing" "$scratch/commit-timing-client.h"
wayland-scanner private-code "$timing" "$scratch/commit-timing.c"
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
read -r -a flags <<< "$(pkg-config --cflags --libs sdl3 wayland-client wayland-server)"
if [[ ${1-} == --worker ]]; then
    shift
    [[ $# == 1 && -x $1 ]] || { echo 'expected --worker /path/to/core.vrr.worker' >&2; exit 2; }
    # This checks the same loader and broker as the viewer with test pipes.
    # The SDK's process restrictions are exercised by the backend integration tests.
    for source in pacing_broker core-vrr/test_pipes; do
        object="$scratch/${source##*/}.o"
        c++ -std=c++17 -Wall -Wextra -Werror -c "$repo/modules/client/$source.cpp" -o "$object"
        flags+=("$object")
    done
    flags+=(-DM7_TEST_PACING_BROKER -lstdc++)
fi
cc -Wall -Wextra -Werror -I"$scratch" "$repo/runtime/native/tests/wayland_feedback.c" \
    "$scratch/presentation-time.c" "$scratch/commit-timing.c" -ldl "${flags[@]}" -o "$scratch/test"
timeout 5s "$scratch/test" "$@" > "$scratch/result" 2> "$scratch/trace" || { cat "$scratch/trace" >&2; exit 1; }
cat "$scratch/trace" >&2
grep -Fq '[fsr-v1] id=102 result=original ' "$scratch/trace"
grep -Fq '[fsr-v1] id=104 result=sent_id ' "$scratch/trace"
grep -Fq '[fsr-v1] id=105 result=discarded ' "$scratch/trace"
grep -Fq '[fsr-v1] id=106 callback=5000000 bridge=' "$scratch/trace"
grep -Fq '[fsr-v1] id=106 result=clock_read ' "$scratch/trace"
cat "$scratch/result"
# Only the tracker with explicit per-frame logging should print IDs.
[[ $(grep -c '^\[wayland\] requested frame=' "$scratch/result") == 9 ]]
grep -q '^\[wayland\] presented frame=2 ' "$scratch/result"
grep -q '^\[wayland\] discarded frame=3 ' "$scratch/result"
grep -Fqx '[wayland] totals requested=9 presented=2 discarded=1 pending_disposed=6 capacity_withheld=1 unavailable_withheld=1 inactive_withheld=1 resizing_withheld=2 retired_callbacks=1' "$scratch/result"
for scenario in peer-loss-request peer-loss-poll peer-hangup; do
    timeout 5s "$scratch/test" "--$scenario" > "$scratch/loss" 2> "$scratch/trace" || { cat "$scratch/trace" >&2; exit 1; }
    cat "$scratch/loss"
    if [[ "$scenario" == peer-hangup ]]; then
        grep -Fqx '[fixture] peer HUP observable before a display error, with timestamps queued' "$scratch/loss"
        grep -Eq '^\[wayland\] display socket unavailable; revents=0x[0-9a-f]+ probe_error=0; further correlation disabled$' "$scratch/loss"
    else
        grep -Eq '^\[fixture\] peer HUP recorded as display error=[1-9][0-9]* with timestamps queued$' "$scratch/loss"
        grep -Eq '^\[wayland\] display error=[1-9][0-9]*; further correlation disabled$' "$scratch/loss"
    fi
    grep -Eq '^\[wayland\] disposed frame=13 feedback=[0-9]+ generation=2$' "$scratch/loss"
    grep -Fqx '[wayland] totals requested=9 presented=1 discarded=1 pending_disposed=7 capacity_withheld=1 unavailable_withheld=1 inactive_withheld=1 resizing_withheld=2 retired_callbacks=0' "$scratch/loss"
done
