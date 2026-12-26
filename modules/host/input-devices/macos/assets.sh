#!/bin/bash
# Prepare private build inputs and exact upstream notices. Also usable on a
# non-Mac packaging worker to populate the cache ahead of an offline build.
set -euo pipefail
[[ $# == 2 ]] || { echo 'Usage: bash assets.sh CACHE_DIR EMPTY_WORK_DIR' >&2; exit 2; }
src=$(cd "$(dirname "$0")" && pwd -P)
mkdir -p "$1"
cache=$(cd "$1" && pwd -P)
work=$(cd "$2" && pwd -P)
mkdir "$work/inputs" "$work/notices"

# Verify the private copy that is actually consumed by the build. Reject
# stale or modified cached files rather than silently replacing user input.
fetch() {
    local name=$1 hash=$2 url=$3 override=$4 input output download=0
    input=${override:-"$cache/$name"}
    output="$work/inputs/$name"
    if [[ -f "$input" ]]; then
        cp "$input" "$output"
    elif [[ -n "$override" || ${STREAMING_CONTROLLER_OFFLINE:-0} != 0 ]]; then
        echo "Missing offline controller input: $input" >&2
        return 1
    else
        curl --fail --silent --show-error --location --proto '=https' "$url" -o "$output"
        download=1
    fi
    (cd "$work/inputs" && printf '%s  %s\n' "$hash" "$name" | shasum -a 256 -c -)
    if [[ $download == 1 ]]; then
        local save
        save=$(mktemp "$cache/.$name.XXXXXXXX")
        cp "$output" "$save"
        mv -n "$save" "$cache/$name"
        rm -f "$save"
    fi
}

fetch MacUSBIP-0.1.58.zip \
    20f7db26328f14b6a7015dba9518f9d01e635b1c56d8a33990a17f543e3bc941 \
    https://github.com/tarekwasfy01/MacUSBIP/releases/download/v0.1.58/MacUSBIP-0.1.58-app.zip \
    "${SDK_MACUSBIP_ZIP:-}"
fetch MacUSBIP-0.1.58.tar.gz \
    2c21eaef8d1da0319189f12261285a26507962fbd971278ad928106e952642e8 \
    https://codeload.github.com/tarekwasfy01/MacUSBIP/tar.gz/refs/tags/v0.1.58 \
    "${SDK_MACUSBIP_SOURCE_ARCHIVE:-}"
fetch libASPL-3.1.2.tar.gz \
    428f1ed5cecea725ac4e2db3ab65889a72d133cff8d23ac21b07bf6e2f0561e4 \
    https://codeload.github.com/gavv/libASPL/tar.gz/refs/tags/v3.1.2 \
    "${SDK_LIBASPL_ARCHIVE:-}"

# Keep the layout referenced by the receiver's original THIRD-PARTY-NOTICES.
# Never add files inside the signed app.
cd "$work/notices"
tar -xzf "$work/inputs/MacUSBIP-0.1.58.tar.gz" \
    MacUSBIP-0.1.58/{LICENSE,THIRD-PARTY-NOTICES.md,licenses,Server/usbipd-peer/LICENSE} \
    MacUSBIP-0.1.58/ThirdParty/libASPL/{LICENSE,LICENSE.apple2012,LICENSE.apple2020}
tar -xzf "$work/inputs/libASPL-3.1.2.tar.gz" \
    libASPL-3.1.2/{LICENSE,LICENSE.apple2012,LICENSE.apple2020}
cp "$src"/{SOURCES.md,LICENSE.inputtino} "$src/../LICENSE.libvirtualgamepad" .
# Some upstream text files carry executable modes. Package them as data.
find . -type f -exec chmod 644 {} +
