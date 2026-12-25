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
read -r -a flags <<< "$(pkg-config --cflags --libs sdl2 wayland-client wayland-server)"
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
[[ $(grep -c '^\[wayland\] requested frame=' "$scratch/result") == 8 ]]
grep -q '^\[wayland\] presented frame=2 ' "$scratch/result"
grep -q '^\[wayland\] discarded frame=3 ' "$scratch/result"
grep -Fqx '[wayland] totals requested=8 presented=1 discarded=1 pending_disposed=6 capacity_withheld=1 unavailable_withheld=1 inactive_withheld=1' "$scratch/result"
