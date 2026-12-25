#!/usr/bin/env bash
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -f "$scratch/clock.o" "$scratch/replay"; rmdir "$scratch"' EXIT
cc -std=c11 -O2 -Wall -Wextra -Werror -c "$repo/runtime/native/tests/fifo_replay.c" -o "$scratch/clock.o"
rustc --edition 2024 -O -C link-arg="$scratch/clock.o" "$repo/scripts/replay-stalls.rs" -o "$scratch/replay"
"$scratch/replay" "$@"
