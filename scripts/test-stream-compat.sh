#!/usr/bin/env bash
# Prove that the package builds without the parent workspace or common-c.
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
cp -R runtime/streaming "$tmp/library"
cp client/include/stream_compat.h "$tmp/library/include/"
cd "$tmp/library"
export CARGO_TARGET_DIR="$tmp/build"
cargo test --offline
cargo build --locked --offline
cc -std=c11 -Werror -Wall -Wextra -Iinclude tests/public_api.c \
    "$tmp/build/debug/libstream_compat.a" -ldl -lpthread -lm -o "$tmp/check"
"$tmp/check"
printf '%s\n' 'Standalone build and public C API passed.'
