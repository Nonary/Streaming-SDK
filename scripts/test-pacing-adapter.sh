#!/usr/bin/env bash
set -euo pipefail
# Optional path to a built streaming-plugins-c library for the standalone C presenter.
if [[ -n ${1:-} ]]; then manager=$(realpath "$1"); fi
cd "$(dirname "$0")/.."
scratch=$(mktemp -d); trap 'rm -rf "$scratch"' EXIT
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
vrr=modules/client/qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr
cc -std=c11 -Wall -Wextra -Werror runtime/native/tests/fixed_handoff.c -o "$scratch/handoff"
cc -std=c11 -Wall -Wextra -Werror runtime/native/tests/presentation_timing.c -o "$scratch/timing"
"$scratch/timing"
"$scratch/handoff"
cc -std=c11 -Wall -Wextra -Werror runtime/native/tests/repair_planning.c -o "$scratch/planning"
"$scratch/planning"
cc -std=c11 -Wall -Wextra -Werror runtime/native/tests/wayland_cadence.c -o "$scratch/cadence"
"$scratch/cadence"
c++ -std=c++17 -O2 runtime/native/tests/scheduled_refresh.cpp -o "$scratch/slots"
"$scratch/slots"
c++ -std=c++17 -O2 runtime/native/tests/compact_stats.cpp runtime/native/stream_stats.cpp -o "$scratch/compact"
"$scratch/compact"
cmake -S modules/client/core-vrr -B "$scratch/plugin" -DCMAKE_BUILD_TYPE=Release
cmake --build "$scratch/plugin" --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-4}"
c++ -std=c++17 -O2 runtime/native/tests/pacing_adapter.cpp -ldl -o "$scratch/replay"
"$scratch/replay" "$scratch/plugin/core.vrr.so"
cc -std=c11 -Wall -Wextra -Werror -shared -fPIC -Iclient/include client/examples/pacing/cushion.c -o "$scratch/cushion.so"
cc -std=c11 -Wall -Wextra -Werror -shared -fPIC runtime/native/tests/pacing_addon.c -o "$scratch/addon.so"
cc -std=gnu11 -Wall -Wextra -Werror -g -fsanitize=address,undefined runtime/native/tests/pacing_stack.c -ldl -o "$scratch/stack"
"$scratch/stack" "$scratch/plugin/core.vrr.so" "$scratch/cushion.so" "$scratch/addon.so"
if [[ -n ${1:-} ]]; then
  mkdir -m 700 "$scratch/data" "$scratch/base" "$scratch/both"
  for dir in base both; do
    cp modules/client/core-vrr/video-pacing.json "$scratch/plugin/core.vrr.so" "$scratch/$dir/"
  done
  cp "$scratch/cushion.so" "$scratch/both/core.vrr.cushion.so"
  cp client/examples/pacing/video-pacing.cushion.json "$scratch/both/"
  # The stock package is exclusive. Opt in only for this stacked fixture.
  sed -i 's/"video-pacing":"exclusive"/"video-pacing":"stackable"/' "$scratch/both/video-pacing.json"
  cc -std=c11 -Wall -Wextra -Werror -Iclient/include examples/plugin-only/pacing.c "$manager" \
    -Wl,-rpath,"$(dirname "$manager")" -o "$scratch/presenter"
  "$scratch/presenter" "$scratch/data" "$scratch/base" "$scratch/both"
fi
c++ -std=c++17 -O2 modules/client/core-repair/test_pacing.cpp $(pkg-config --cflags --libs sdl3) -o "$scratch/repair"
"$scratch/repair" "$scratch/plugin/core.vrr.so"
c++ -std=c++17 -O2 runtime/native/tests/capture_latency.cpp modules/client/pacing.cpp "$vrr/vrrtimingcontroller.cpp" $(pkg-config --cflags --libs libavutil sdl3) -o "$scratch/latency"
"$scratch/latency"
ffmpeg -nostdin -hide_banner -loglevel error -f lavfi -i testsrc2=size=64x64:rate=30 -frames:v 30 -c:v libx264 -bf 2 -x264-params b-adapt=0 -f mpegts "$scratch/reorder.ts"
cc -std=c11 -O2 runtime/native/tests/decoder_timeline.c modules/client/decoder.c $(pkg-config --cflags --libs libavformat libavcodec libavutil libswscale) -o "$scratch/decode"
"$scratch/decode" "$scratch/reorder.ts"
c++ -std=c++20 -O2 modules/client/tests/pacing_sweep.cpp modules/client/pacing.cpp "$vrr/vrrtimingcontroller.cpp" $(pkg-config --cflags --libs libavutil sdl3) -o "$scratch/sweep"
"$scratch/sweep"
"$scratch/sweep" --near-refresh
