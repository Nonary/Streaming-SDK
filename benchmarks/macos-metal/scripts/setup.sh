#!/bin/sh
# Download the pinned media libraries, build the player and get the clips.
# Everything goes to $BENCH_WORK (default: ../work). Needs cargo, cmake and pkg-config,
# plus ffmpeg with libx265 for MAKE_CLIPS=1.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
B=${BENCH_WORK:-$here/../work}
mkdir -p "$B" && B=$(cd "$B" && pwd)
export BENCH_WORK="$B"
prefix=$B/deps
if [ ! -f "$prefix/.ready" ]; then
  curl -fsSL --retry 3 https://github.com/moonlight-stream/moonlight-qt-deps/releases/download/v8/macOS-universal.zip -o "$B/deps.zip"
  echo "a671b212d7fa7b73eaa7be2b8f50e69009f2a6c9fcc14439910682a6e56a6501  $B/deps.zip" | shasum -a 256 -c -
  unzip -q -o "$B/deps.zip" -d "$prefix"
  for lib in avcodec.62 avutil.60 swscale.9 ssl.3 crypto.3 opus.0; do
    ln -sf "lib$lib.dylib" "$prefix/lib/lib${lib%.*}.dylib"
  done
  # The archive has no .pc files.
  mkdir -p "$prefix/lib/pkgconfig"
  pc() {
    printf 'Name: %s\nDescription: moonlight-qt-deps %s\nVersion: %s\nCflags: -I%s/include -I%s/include/SDL2\nLibs: -L%s/lib %s\n' \
      "$1" "$1" "$2" "$prefix" "$prefix" "$prefix" "$3" > "$prefix/lib/pkgconfig/$1.pc"
  }
  pc libavcodec 62.28.101 -lavcodec; pc libavutil 60.26.101 -lavutil; pc libswscale 9.5.101 -lswscale
  pc openssl 3.6.3 "-lssl -lcrypto"; pc opus 1 -lopus; pc sdl2 2.32.70 -lSDL2; pc sdl3 3.4.12 -lSDL3
  touch "$prefix/.ready"
fi
export OPENSSL_DIR="$prefix" OPENSSL_ROOT_DIR="$prefix" MACOSX_DEPLOYMENT_TARGET=13.0
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig"
export RUSTFLAGS="-C link-arg=-Wl,-rpath,@executable_path/../Frameworks"
export CARGO_TARGET_DIR="$B/target"
cargo build --manifest-path "$repo/examples/client/Cargo.toml" --locked --release
# Real files, as packaged: the libraries find each other in ../Frameworks.
mkdir -p "$B/app/MacOS" "$B/app/Frameworks"
find "$prefix/lib" -maxdepth 1 -type f -name '*.dylib' -exec cp {} "$B/app/Frameworks/" \;
cp "$B/target/release/standalone-client" "$B/app/MacOS/standalone-client"
# make_clips.py does not give byte-identical files each time, so the measured
# clips are downloaded. MAKE_CLIPS=1 makes new ones instead.
if [ ! -f "$B/clips/manifest.json" ]; then
  if [ "${MAKE_CLIPS:-0}" = 1 ]; then
    python3 -B "$here/make_clips.py"
  else
    curl -fL --retry 3 https://github.com/NickMagic25/Streaming-SDK/releases/download/macos-metal-poc-data/macos-metal-clips.tar -o "$B/clips.tar"
    echo "f3c823197c3e68727be5f31bb5f0ac109a657fea0e464ab90882e7bd40f191c4  $B/clips.tar" | shasum -a 256 -c -
    tar -xf "$B/clips.tar" -C "$B"
  fi
fi
echo "ready in $B"
