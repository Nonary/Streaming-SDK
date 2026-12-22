#!/usr/bin/env bash
# Linux native release artifacts. Use the same GPU development packages as
# the target distribution. Only the requested artifact is compiled.
set -euo pipefail
out=$(realpath -m "${2:?output directory}")
mkdir -p "$out"
cd "$(dirname "$0")"
flags=(-O2 -fPIC -shared -Wl,-z,defs -Wl,-Bsymbolic-functions)
packages=(libavcodec libavutil libswscale)
case "${1:?host.encode or client.decode}" in
    client.decode)
        sources=(client/decoder.c decode/clock.c) ;;
    host.encode)
        cd host/encode/src/ffmpeg
        sources=(abi.c)
        if pkg-config --exists ffnvcodec && [[ $(getconf LONG_BIT) == 64 ]]; then
            flags+=(-DVIBE_FFMPEG_CUDA)
            packages+=(ffnvcodec)
        fi
        if pkg-config --atleast-version=1.9.0 libva; then
            flags+=(-DVIBE_FFMPEG_VAAPI_RC -DVIBE_FFMPEG_VAAPI_DMA)
            sources+=(vaapi_rc.c)
            packages+=(libva)
        fi
        if pkg-config --atleast-version=60 libavutil && pkg-config --exists vulkan; then
            flags+=(-DVIBE_FFMPEG_VULKAN_DMA)
            sources+=(dmabuf_vulkan.c)
            packages+=(vulkan)
        fi
        if (( ${#sources[@]} > 1 )); then sources+=(dmabuf.c); fi ;;
    *) echo 'expected host.encode or client.decode' >&2; exit 2 ;;
esac
pkg-config --exists "${packages[@]}"
# shellcheck disable=SC2046
"${CC:-cc}" "${flags[@]}" "${sources[@]}" $(pkg-config --cflags --libs "${packages[@]}") -lm -ldl -o "$out/$1.so"
