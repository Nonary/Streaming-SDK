#!/usr/bin/env bash
# Decode at a non-default geometry; independently compare canonical planar bytes.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
player=(cargo run --manifest-path "${1:-$repo/examples/client/Cargo.toml}" --locked --offline -- video-fixture)
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
ffmpeg -v error -f lavfi -i testsrc2=size=1920x1080:rate=30 -frames:v 4 -c:v libx264 -preset ultrafast -tune zerolatency -threads 2 -f h264 "$tmp/clip"
ffprobe -v error -show_entries packet=size -of csv=p=0 "$tmp/clip" > "$tmp/sizes"
python3 - "$tmp" <<'PY'
from pathlib import Path
import sys
p=Path(sys.argv[1]); source=(p/'clip').open('rb')
with (p/'units').open('wb') as out:
    for n in map(int,(p/'sizes').read_text().split()):
        out.write(n.to_bytes(4,'big'));out.write(source.read(n))
PY
expected=$(ffmpeg -v error -i "$tmp/clip" -pix_fmt yuv420p -f rawvideo - | sha256sum | cut -d' ' -f1)
SDL_VIDEODRIVER=dummy "${player[@]}" "$tmp/units" --mode=1920x1080x30 >"$tmp/result"
grep -Fx "canonical planar SHA-256: $expected" "$tmp/result"
if SDL_VIDEODRIVER=dummy "${player[@]}" "$tmp/units" --mode=1280x720x30 >"$tmp/mismatch" 2>&1; then
    echo 'unexpected decode with mismatched dimensions' >&2; exit 1
fi
