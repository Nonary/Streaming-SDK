#!/usr/bin/env bash
# Exercise real font rendering and matched timing on an in-memory SDL surface.
set -euo pipefail
cd "$(dirname "$0")/../runtime"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
read -r -a cflags <<< "$(pkg-config --cflags sdl3 freetype2)"
read -r -a libs <<< "$(pkg-config --libs sdl3 freetype2)"
cc -std=c11 -O2 -Wall -Wextra -Werror "${cflags[@]}" -c native/tests/sdl_hud.c -o "$scratch/hud.o"
c++ -std=c++17 -O2 native/stream_stats.cpp native/sdl_timing.cpp \
    "$scratch/hud.o" "${libs[@]}" -o "$scratch/test"
"$scratch/test" "$@"
