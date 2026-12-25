#!/bin/sh
# Each public header must work without include paths from a Tsuki checkout.
set -eu
cd "$(dirname "$0")"
if [ "$#" -gt 1 ] || { [ "$#" -eq 1 ] && [ "$1" != --draw ]; }; then
    echo "Usage: sh client/test-headers.sh [--draw]" >&2
    exit 2
fi
# Standalone SDK builds also carry Vulkan headers with the codec.
vk=../runtime/vendor/pyro/pyrowave/pyrowave/Granite/third_party/khronos/vulkan-headers/include
for header in include/*.h include/pyro/*.h ../runtime/streaming/include/*.h; do
    printf '#include "%s"\n' "${header#include/}" | "${CC:-cc}" -Iinclude -I"$vk" -std=c11 -Werror -x c -fsyntax-only -
    printf '#include "%s"\n' "${header#include/}" | "${CXX:-c++}" -Iinclude -I"$vk" -std=c++17 -Werror -x c++ -fsyntax-only -
done
# Zoom and Pattern have no graphics-library dependency.
option=${1:-}
set -- examples/levels.c examples/pacing/cushion.c examples/draw/zoom.c \
    examples/draw/pattern.c examples/draw/vulkan/inset.c ../runtime/streaming/tests/public_api.c
if [ "$option" = --draw ]; then
    set -- "$@" examples/draw/warm.c examples/draw/vignette.c examples/draw/split.c \
        examples/draw/cursor.c examples/draw/menu.c
fi
for example do
    "${CC:-cc}" -Iinclude -I"$vk" -std=c11 -Wall -Wextra -Werror -fsyntax-only "$example"
done
