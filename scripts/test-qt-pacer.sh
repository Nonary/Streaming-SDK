#!/usr/bin/env bash
# Preserve the vendored Qt worker and fixed-refresh regression contracts.
set -euo pipefail
cd "$(dirname "$0")/../modules/client/qt-vrr"
scratch=$(mktemp -d); trap 'rm -rf "$scratch"' EXIT
vrr=app/streaming/video/ffmpeg-renderers/pacer/vrr
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
c++ -DM7_QT_REPLAY_PRESETS -std=c++17 -O2 tests/vrr/tst_vrrtimingcontroller.cpp "$vrr/vrrtimingcontroller.cpp" "$vrr/vrrtargetwaiter.cpp" $(pkg-config --cflags --libs libavutil sdl3) -o "$scratch/replay"
"$scratch/replay"
