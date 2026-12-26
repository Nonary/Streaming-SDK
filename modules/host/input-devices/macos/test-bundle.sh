#!/bin/bash
# No administrator operations. Supply a populated cache or explicit archive paths.
set -euo pipefail
[[ $# == 1 ]] || { echo 'Usage: bash test-bundle.sh CACHE_DIR' >&2; exit 2; }
src=$(cd "$(dirname "$0")" && pwd -P)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/controller-test.XXXXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
export STREAMING_CONTROLLER_OFFLINE=1
stage="$tmp/staging with spaces"
app="$tmp/Test Host.app"
mkdir -p "$stage" "$app/Contents/MacOS"
echo '<plist version="1.0"><dict/></plist>' > "$app/Contents/Info.plist"
bash "$src/assets.sh" "$1" "$stage"
cache="$stage/inputs"
unset SDK_MACUSBIP_ZIP SDK_MACUSBIP_SOURCE_ARCHIVE SDK_LIBASPL_ARCHIVE
cmp "$src/LICENSE.inputtino" "$stage/notices/LICENSE.inputtino"
cmp "$src/../LICENSE.libvirtualgamepad" "$stage/notices/LICENSE.libvirtualgamepad"
for file in "$stage/notices/MacUSBIP-0.1.58"/{LICENSE,THIRD-PARTY-NOTICES.md,Server/usbipd-peer/LICENSE,licenses/*.txt}; do
    name=${file#"$stage/notices/"}
    tar -xOf "$cache/MacUSBIP-0.1.58.tar.gz" "$name" | cmp - "$file"
done

reject() {
    local cache_dir=$1 expected=$2
    if bash "$src/bundle.sh" "$app" "$cache_dir" >"$tmp/log" 2>&1 || ! grep -Fq "$expected" "$tmp/log"; then
        cat "$tmp/log" >&2
        echo "Did not reject build for expected reason ($expected)" >&2
        exit 1
    fi
    [[ ! -e "$app/Contents/Resources/Controllers" ]]
}
reject "$tmp/empty" 'Missing offline controller input'
for archive in "$cache"/*; do
    mv "$archive" "$tmp/valid"
    echo altered > "$archive"
    reject "$cache" "$(basename "$archive"): FAILED"
    mv -f "$tmp/valid" "$archive"
done
ln -s "$tmp" "$app/Contents/Helpers"
reject "$cache" 'Refusing linked app directory'
unlink "$app/Contents/Helpers"
mkdir "$app/Contents/_CodeSignature"
reject "$cache" 'Refusing to replace'
rmdir "$app/Contents/_CodeSignature"
echo 'Verified pinned archives, upstream notices and safe staging failures.'

if [[ $(uname -s) == Darwin ]]; then
    bash "$src/bundle.sh" "$app" "$cache"
    bash "$src/verify.sh" "$app"
    mv "$app/Contents/Resources/Controllers/notices/MacUSBIP-0.1.58/LICENSE" "$tmp/license"
    if bash "$src/verify.sh" "$app" >"$tmp/log" 2>&1 || ! grep -Fq 'Missing controller notice' "$tmp/log"; then
        echo 'Missing license was not detected.' >&2
        exit 1
    fi
    echo 'Verified nested macOS payload and required notice check.'
fi
