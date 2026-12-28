#!/usr/bin/env bash
# Exercise common-c callback routing on SDL's virtual controller (no hardware).
set -euo pipefail
cd "$(dirname "$0")/.."
common=runtime/vendor/common
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
if [[ -n ${MOONLIGHT_COMMON_CHECKOUT:-} ]]; then
    git -C "$MOONLIGHT_COMMON_CHECKOUT" archive 94c65fd364d17b223f00a8763c9a5d94a66cb8dd src | tar -x -C "$out"
    common=$out
fi
ds=runtime/native/dualsense
qt=$ds/qt/app/streaming/input
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
audio=(sdl3 opus)
flags=()
if [[ $(uname -s) == Linux ]] && pkg-config --exists alsa; then
    audio+=(alsa)
    flags+=(-DHAVE_DUALSENSE_ALSA)
fi
${CXX:-c++} "${flags[@]}" -std=c++17 -pthread -I"$common/src" -Iruntime/streaming/include -Iruntime/native -I"$ds" \
    $(pkg-config --cflags "${audio[@]}") \
    runtime/native/tests/dualsense_feedback.cpp "$ds/feedback.cpp" \
    "$qt/dualsensehid.cpp" "$qt/dualsensehaptics.cpp" \
    $(pkg-config --libs "${audio[@]}") -o "$out/feedback"
"$out/feedback"
