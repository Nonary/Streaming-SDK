#!/bin/bash
# Build the optional driver without installing or loading it.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd -P)
mkdir -p "${1:?usage: bash build.sh OUTPUT_DIRECTORY}"
out=$(cd "$1" && pwd -P)
archive="$out/libASPL-3.1.2.tar.gz"
if [[ ! -f "$archive" ]]; then
    curl -fLsS https://codeload.github.com/gavv/libASPL/tar.gz/refs/tags/v3.1.2 -o "$archive.part"
    mv "$archive.part" "$archive"
fi
echo "428f1ed5cecea725ac4e2db3ab65889a72d133cff8d23ac21b07bf6e2f0561e4  $archive" | shasum -a 256 -c -
work=$(mktemp -d "$out/build.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
tar -C "$work" -xzf "$archive"
aspl="$work/libASPL-3.1.2"
driver="$work/StreamingHaptics.driver"
mkdir -p "$driver/Contents/"{MacOS,Resources}
cp "$src/Info.plist" "$driver/Contents/"
cp "$aspl"/LICENSE* "$driver/Contents/Resources/"
# Keep generated objects off the source tree. The tests do not load a
# plug-in into CoreAudio or require a running stream.
cd "$work"
flags=(-std=c++17 -O2 -mmacosx-version-min=14.0 -fvisibility=hidden -Wno-reorder-init-list -I "$aspl/include")
frameworks=(-framework CoreAudio -framework CoreFoundation)
xcrun clang++ "${flags[@]}" -c "$aspl"/src/*.cpp
xcrun clang++ "${flags[@]}" "$src/DriverTest.cpp" ./*.o "${frameworks[@]}" -o DriverTest
./DriverTest
xcrun clang++ "${flags[@]}" "$src/Driver.cpp" ./*.o "${frameworks[@]}" -bundle -o "$driver/Contents/MacOS/StreamingHaptics"
xcrun clang -std=gnu11 -O2 -Wall -Wextra -Werror "$src/dualsense-check.c" "${frameworks[@]}" -o "$out/dualsense-check"
codesign --force --sign "${SIGN_IDENTITY:--}" --timestamp=none "$driver"
codesign --verify --strict "$driver"
if [[ -e "$out/StreamingHaptics.driver" ]]; then
    echo "Select an output directory without an existing driver." >&2
    exit 1
fi
mv "$driver" "$out/"
echo "$out/StreamingHaptics.driver"
