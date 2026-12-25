#!/usr/bin/env bash
# Compare two built core.vrr providers, optionally with exported DXGI recordings.
set -euo pipefail
if (( $# < 2 )); then
    echo "usage: $0 OLD.so NEW.so [frames.csv ...]" >&2
    exit 2
fi
scratch=$(mktemp -d); trap 'rm -rf "$scratch"' EXIT
"${CXX:-c++}" -std=c++17 -O2 -Wall -Wextra -Werror \
    "$(dirname "$0")/../runtime/native/tests/tolerance_replay.cpp" -ldl -o "$scratch/replay"
"$scratch/replay" "$(realpath "$1")" "$(realpath "$2")" "${@:3}"
