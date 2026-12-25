#!/usr/bin/env bash
# Build the complete offline buffer gate. Pass extra arguments to ctest.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
if [[ -n "${VRR_TEST_BUILD:-}" ]]; then
    build=$VRR_TEST_BUILD
else
    build=$(mktemp -d)
    trap 'rm -rf -- "$build"' EXIT
fi
cmake -S "$repo/modules/client/qt-vrr/tests/vrr" -B "$build" -DCMAKE_BUILD_TYPE=Release
cmake --build "$build" --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-4}"
ctest --test-dir "$build" --output-on-failure --timeout 180 "$@"
