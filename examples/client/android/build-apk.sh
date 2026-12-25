#!/usr/bin/env bash
# Build an unsigned standalone activity from the SDK's example crate.
set -euo pipefail
if [[ $# -ne 1 || $1 != *.apk ]]; then
    echo "Usage: $0 /path/to/standalone-unsigned.apk" >&2
    exit 2
fi
output=$(realpath -m -- "$1")
[[ ! -e $output ]] || { echo "Output already exists: $output" >&2; exit 1; }
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
: "${STREAMING_ANDROID_JNILIBS:?Source the SDK Android dependency env.sh first}"
: "${STREAMING_SDL_JAVA:?Source the SDK Android dependency env.sh first}"
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"
tools="$ANDROID_HOME/build-tools/${ANDROID_BUILD_TOOLS:-35.0.0}"
android="$ANDROID_HOME/platforms/android-35/android.jar"
api=${ANDROID_API:-26}
[[ $api =~ ^[0-9]+$ && $api -ge 26 && $api -le 35 ]] || { echo "Expected Android API 26 to 35" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

# Cargo reports the artifact location even when a consuming project moves target/.
cargo build --manifest-path "$here/../Cargo.toml" --locked --release \
    --target aarch64-linux-android --example main --message-format=json-render-diagnostics \
    >"$work/artifacts.jsonl"
library=$(python3 - "$work/artifacts.jsonl" <<'PY'
import json, sys
with open(sys.argv[1]) as source:
    binaries = [path for line in source for item in [json.loads(line)]
                if item.get("reason") == "compiler-artifact" and item["target"]["name"] == "main"
                for path in item["filenames"] if path.endswith("/libmain.so")]
[artifact] = binaries
print(artifact)
PY
)

mkdir -p "$work/classes" "$work/dex"
javac --release 8 -classpath "$android" -d "$work/classes" "$STREAMING_SDL_JAVA"/org/libsdl/app/*.java
jar cf "$work/sdl.jar" -C "$work/classes" .
"$tools/d8" --lib "$android" --min-api "$api" --output "$work/dex" "$work/sdl.jar"
"$tools/aapt2" link --manifest "$here/AndroidManifest.xml" --min-sdk-version "$api" \
    -I "$android" -o "$work/unsigned.apk"
python3 - "$work" "$library" "$STREAMING_ANDROID_JNILIBS/arm64-v8a" <<'PY'
from pathlib import Path
import sys, zipfile
work, library, deps = map(Path, sys.argv[1:])
# Native libraries are uncompressed to allow the package manager to map them.
with zipfile.ZipFile(work / "unsigned.apk", "a") as apk:
    apk.write(work / "dex/classes.dex", "classes.dex", compress_type=zipfile.ZIP_DEFLATED)
    for binary in [library] + [deps / name for name in (
            "libSDL2.so", "libc++_shared.so", "libavcodec.so", "libavutil.so", "libswscale.so")]:
        apk.write(binary, f"lib/arm64-v8a/{binary.name}")
PY
"$tools/zipalign" -P 16 4 "$work/unsigned.apk" "$work/aligned.apk"
"$tools/zipalign" -c -P 16 4 "$work/aligned.apk"

# Check the compiled manifest. This offline example needs no permissions.
"$tools/aapt2" dump permissions "$work/aligned.apk" > "$work/permissions"
if [[ $(<"$work/permissions") != "package: io.nonary.streaming.example" ]]; then
    echo "Unexpected permissions or package in the offline example" >&2
    cat "$work/permissions" >&2
    exit 1
fi
"$tools/aapt2" dump xmltree "$work/aligned.apk" --file AndroidManifest.xml > "$work/manifest"
for attribute in "minSdkVersion.*=$api" 'targetSdkVersion.*=35' 'allowBackup.*=false'; do
    grep -Eq ":${attribute}$" "$work/manifest" || {
        echo "Unexpected manifest value for ${attribute%%.*}" >&2
        exit 1
    }
done
cp -- "$work/aligned.apk" "$output"
echo "Built unsigned Android example at $output"
