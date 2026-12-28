#!/usr/bin/env bash
# Build the pinned SDL 3 into a prefix, for Linux releases without a package.
set -euo pipefail
prefix=${1:?Usage: build-sdl3.sh PREFIX}
version=3.4.12
sha256=f07b958a9ac5020fb7a44cadb957f658b2149c3c8abb4f63145fac9303249db7
# Keep an earlier build only if it is complete and new enough.
if PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig" PKG_CONFIG_PATH='' pkg-config --atleast-version=3.4.0 sdl3 &&
    compgen -G "$prefix/lib/libSDL3.*" >/dev/null; then
    exit 0
fi
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
curl -fL --retry 3 -o "$scratch/sdl.tar.gz" "https://www.libsdl.org/release/SDL3-$version.tar.gz"
printf '%s  %s\n' "$sha256" "$scratch/sdl.tar.gz" | sha256sum -c -
tar -xzf "$scratch/sdl.tar.gz" -C "$scratch"
cmake -S "$scratch/SDL3-$version" -B "$scratch/build" -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_INSTALL_LIBDIR=lib \
    -DSDL_STATIC=OFF -DSDL_TEST_LIBRARY=OFF -DSDL_TESTS=OFF
cmake --build "$scratch/build" --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-2}"
cmake --install "$scratch/build"
