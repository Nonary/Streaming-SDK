#!/usr/bin/env bash
# Build the Android ARM64 native dependencies on Linux without changing the host.
set -euo pipefail

[[ $# == 1 ]] || { echo "Usage: $0 OUTPUT_DIRECTORY" >&2; exit 2; }
work=$(realpath -m -- "$1")
cache=$(realpath -m -- "${STREAMING_ANDROID_CACHE:-$work/sources}")
prefix="$work/prefix"
src="$work/src"
builder="$work/build"
jobs=${JOBS:-4}
api=${ANDROID_API:-26}
export ANDROID_NDK_HOME
ANDROID_NDK_HOME=$(realpath -e -- "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to your Android NDK}")
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME" ANDROID_NDK="$ANDROID_NDK_HOME"
tool="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
cc="$tool/aarch64-linux-android$api-clang"
if [[ ! -x $cc || ! $api =~ ^[0-9]+$ || $api -lt 26 || ! $jobs =~ ^[1-9][0-9]*$ ]]; then
    echo "Expected a Linux x86-64 NDK, Android API 26 or later, and a positive JOBS setting." >&2
    exit 2
fi
if [[ $work$ANDROID_NDK_HOME =~ [^a-zA-Z0-9_./+-] ]]; then
    echo "Use simple NDK and build paths without spaces or shell metacharacters." >&2
    exit 2
fi
for command in cmake ninja curl python3 make tar perl pkg-config sha256sum; do
    command -v "$command" > /dev/null || { echo "Missing $command" >&2; exit 2; }
done
# Cross builds must not pick up Linux headers or libraries via the environment.
unset CC CXX CFLAGS CXXFLAGS CPPFLAGS LDFLAGS AR RANLIB PKG_CONFIG_SYSROOT_DIR
export PATH="$tool:$PATH" PKG_CONFIG_PATH= PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"
for path in "$src" "$builder" "$prefix" "$work/jniLibs" "$work/env.sh"; do
    if [[ -e $path || -L $path ]]; then
        echo "Use a fresh output directory. Found $path." >&2
        exit 2
    fi
done
mkdir -p "$work" "$cache"
mkdir "$src" "$builder" "$prefix" "$work/jniLibs"

fetch() {
    local name=$1 digest=$2 url=$3 file="$cache/${3##*/}"
    if [[ ! -f $file ]]; then
        local tmp
        tmp=$(mktemp "$cache/.download-XXXXXXXX")
        curl --fail --location --proto '=https' --proto-redir '=https' --retry 3 -o "$tmp" "$url"
        echo "$digest  $tmp" | sha256sum --check -
        mv -- "$tmp" "$file"
    fi
    echo "$digest  $file" | sha256sum --check -
    mkdir "$src/$name"
    tar --no-same-owner --strip-components=1 -xf "$file" -C "$src/$name"
}

fetch openssl 809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03 \
    https://github.com/openssl/openssl/releases/download/openssl-3.5.10/openssl-3.5.10.tar.gz
fetch ffmpeg 1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433 \
    https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz
fetch opus 6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1 \
    https://downloads.xiph.org/releases/opus/opus-1.6.1.tar.gz
fetch SDL3 f07b958a9ac5020fb7a44cadb957f658b2149c3c8abb4f63145fac9303249db7 \
    https://www.libsdl.org/release/SDL3-3.4.12.tar.gz
fetch freetype 93cd47eb719c325107f2d3cf087d06299e944c3b48a40b55537302304dea1dd5 \
    https://download.savannah.gnu.org/releases/freetype/freetype-2.15.0.tar.xz
fetch dav1d ca96b1d0ba3f01f55de7231d775892b64994ba061aaeeaaa4f662a390b3abf9e \
    https://download.videolan.org/pub/videolan/dav1d/1.5.5/dav1d-1.5.5.tar.xz
fetch meson 4e076606f2afff7881d195574bddcd8d89286f35a17b4977a216f535dc0c74ac \
    https://files.pythonhosted.org/packages/48/d8/6c1dd1c740b7d5fd73a6ad67900a09e3dd6642013f58fa9e22ae6faaffc7/meson-1.9.1.tar.gz

cmake_android() {
    local name="$1"; shift
    local dir="$builder/$name"
    cmake -S "$src/$name" -B "$dir" -G Ninja \
        -DCMAKE_TOOLCHAIN_FILE="$ANDROID_NDK_HOME/build/cmake/android.toolchain.cmake" \
        -DANDROID_ABI=arm64-v8a -DANDROID_PLATFORM="android-$api" -DANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES=ON \
        -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_INSTALL_LIBDIR=lib \
        -DCMAKE_SHARED_LINKER_FLAGS="-Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384" \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DCMAKE_POLICY_VERSION_MINIMUM=3.5 "$@"
    cmake --build "$dir" --parallel "$jobs"
    cmake --install "$dir"
}

cmake_android SDL3 -DSDL_SHARED=ON -DSDL_STATIC=OFF -DSDL_TEST_LIBRARY=OFF -DSDL_TESTS=OFF -DSDL_ANDROID_JAR=OFF
cmake_android opus -DOPUS_BUILD_SHARED_LIBRARY=OFF -DOPUS_BUILD_TESTING=OFF -DOPUS_BUILD_PROGRAMS=OFF
cmake_android freetype -DBUILD_SHARED_LIBS=OFF -DFT_DISABLE_BZIP2=ON -DFT_DISABLE_HARFBUZZ=ON \
    -DFT_DISABLE_PNG=ON -DFT_DISABLE_BROTLI=ON -DFT_DISABLE_ZLIB=ON

(
    mkdir -p "$builder/openssl"
    cd "$builder/openssl"
    "$src/openssl/Configure" android-arm64 "-D__ANDROID_API__=$api" -fPIC \
        no-shared no-tests no-apps no-docs no-module no-dso \
        --prefix="$prefix" --libdir=lib
    # Configure uses __ANDROID_API__ to select the compiler. That compiler
    # already defines the macro and needs no duplicate -D at compile time.
    make -j"$jobs" CPPFLAGS= build_libs
    make CPPFLAGS= install_dev
)

# FFmpeg's built-in AV1 decoder requires hardware. Link dav1d for software playback.
cat >"$builder/android.ini" <<EOF
[binaries]
c = '$cc'
ar = '$tool/llvm-ar'
strip = '$tool/llvm-strip'
[host_machine]
system = 'android'
cpu_family = 'aarch64'
cpu = 'armv8-a'
endian = 'little'
EOF
python3 "$src/meson/meson.py" setup "$builder/dav1d" "$src/dav1d" \
    --cross-file "$builder/android.ini" --prefix "$prefix" --libdir lib \
    --default-library static --buildtype release -Db_staticpic=true \
    -Denable_tests=false -Denable_tools=false -Denable_docs=false
ninja -C "$builder/dav1d" -j"$jobs" install

(
    mkdir -p "$builder/ffmpeg"
    cd "$builder/ffmpeg"
    "$src/ffmpeg/configure" --prefix="$prefix" --target-os=android --arch=aarch64 \
        --enable-cross-compile --sysroot="${tool%/bin}/sysroot" \
        --cc="$cc" --cxx="$cc++" --ld="$cc" --ar="$tool/llvm-ar" --nm="$tool/llvm-nm" \
        --ranlib="$tool/llvm-ranlib" --strip="$tool/llvm-strip" \
        --pkg-config=pkg-config --pkg-config-flags=--static \
        --extra-ldflags="-Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384" \
        --enable-shared --disable-static --enable-pic --disable-autodetect \
        --disable-doc --disable-programs --disable-network --disable-debug \
        --disable-avdevice --disable-avformat --disable-avfilter --disable-swresample \
        --disable-everything --enable-swscale --enable-jni --enable-mediacodec \
        --enable-libdav1d --enable-decoder=h264,hevc,libdav1d \
        --enable-parser=h264,hevc,av1 --enable-bsf=h264_metadata,hevc_metadata \
        --enable-decoder=h264_mediacodec,hevc_mediacodec,av1_mediacodec \
        --enable-encoder=h264_mediacodec,hevc_mediacodec,av1_mediacodec
    # MediaCodec pads to macroblock boundaries. Its metadata filters restore
    # the requested dimensions for sizes such as 1920x1080.
    for codec in H264_DECODER HEVC_DECODER LIBDAV1D_DECODER H264_METADATA_BSF HEVC_METADATA_BSF \
                 {H264,HEVC,AV1}_MEDIACODEC_{ENCODER,DECODER}; do
        grep -qx "#define CONFIG_${codec} 1" config_components.h || {
            echo "FFmpeg did not enable $codec" >&2
            exit 1
        }
    done
    grep -qx '#define CONFIG_GPL 0' config.h
    grep -qx '#define CONFIG_NONFREE 0' config.h
    make -j"$jobs"
    make install
)

# Check the whole dependency set in one target link without running Android code.
modules=(libavcodec libavutil libswscale sdl3 openssl freetype2 opus)
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
pkg-config --modversion "${modules[@]}"
# shellcheck disable=SC2046
"$cc" -shared -fPIC -Wl,-z,defs,-z,max-page-size=16384 -x c - \
    -Wl,-z,common-page-size=16384 $(pkg-config --cflags --libs "${modules[@]}") -ldl -lm -o "$builder/libprobe.so" <<'C'
#include <SDL3/SDL.h>
#include <ft2build.h>
#include FT_FREETYPE_H
#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libswscale/swscale.h>
#include <openssl/ssl.h>
#include <opus.h>
int streaming_probe(void) {
    FT_Library ft;
    if (FT_Init_FreeType(&ft)) return 1;
    FT_Done_FreeType(ft);
    return !SDL_GetVersion() || !opus_get_version_string() || !TLS_method() ||
           !OpenSSL_version_num() || !swscale_version() || !avutil_version() ||
           !avcodec_find_decoder(AV_CODEC_ID_H264) || !avcodec_find_decoder(AV_CODEC_ID_HEVC) ||
           !avcodec_find_decoder(AV_CODEC_ID_AV1);
}
C

mkdir -p "$work/jniLibs/arm64-v8a"
cp "$prefix/lib/"{libSDL3,libavcodec,libavutil,libswscale}.so \
    "${tool%/bin}/sysroot/usr/lib/aarch64-linux-android/libc++_shared.so" "$work/jniLibs/arm64-v8a/"
for file in "$work"/jniLibs/arm64-v8a/*.so; do
    "$tool/llvm-readelf" -d "$file" | grep -F "Library soname: [${file##*/}]"
    loads=0
    while read -r align; do
        (( ++loads ))
        (( align >= 16384 )) || { echo "Check ELF alignment in $file" >&2; exit 1; }
    done < <("$tool/llvm-readelf" -lW "$file" | awk '$1 == "LOAD" { print $NF }')
    (( loads )) || { echo "Missing ELF load segments in $file" >&2; exit 1; }
done

{
    printf 'export ANDROID_NDK_HOME=%q\n' "$ANDROID_NDK_HOME"
    printf 'export ANDROID_API=%q\n' "$api"
    printf 'export STREAMING_ANDROID_PREFIX=%q\n' "$prefix"
    printf 'export STREAMING_ANDROID_JNILIBS=%q\n' "$work/jniLibs"
    printf 'export STREAMING_SDL_JAVA=%q\n' "$src/SDL3/android-project/app/src/main/java"
    cat <<'ENV'
# Source from Bash in the shell used for Android builds.
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME" ANDROID_NDK="$ANDROID_NDK_HOME"
export ANDROID_TOOLCHAIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64"
export ANDROID_SYSROOT="$ANDROID_TOOLCHAIN/sysroot"
export ANDROID_ABI=arm64-v8a
export CC_aarch64_linux_android="$ANDROID_TOOLCHAIN/bin/aarch64-linux-android${ANDROID_API}-clang"
export CXX_aarch64_linux_android="$CC_aarch64_linux_android++"
export AR_aarch64_linux_android="$ANDROID_TOOLCHAIN/bin/llvm-ar"
export RANLIB_aarch64_linux_android="$ANDROID_TOOLCHAIN/bin/llvm-ranlib"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
# Preserve custom Rust sysroots and other target options.
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS
for _sdk_linkarg in -Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384; do
    if [[ " ${CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS:-} " != *" -C link-arg=$_sdk_linkarg "* ]]; then
        CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS+=" -C link-arg=$_sdk_linkarg"
    fi
done
unset _sdk_linkarg
export CMAKE_TOOLCHAIN_FILE_aarch64_linux_android="$ANDROID_NDK_HOME/build/cmake/android.toolchain.cmake"
export CMAKE_PREFIX_PATH_aarch64_linux_android="$STREAMING_ANDROID_PREFIX"
export AARCH64_LINUX_ANDROID_OPENSSL_DIR="$STREAMING_ANDROID_PREFIX"
export AARCH64_LINUX_ANDROID_OPENSSL_STATIC=1
export PKG_CONFIG_LIBDIR_aarch64_linux_android="$STREAMING_ANDROID_PREFIX/lib/pkgconfig"
export PKG_CONFIG_PATH_aarch64_linux_android=""
export PKG_CONFIG_ALLOW_CROSS_aarch64_linux_android=1
export PKG_CONFIG_LIBDIR="$PKG_CONFIG_LIBDIR_aarch64_linux_android"
export PKG_CONFIG_PATH=""
export PATH="$ANDROID_TOOLCHAIN/bin:$PATH"
ENV
} > "$work/env.sh"
printf 'To build an SDK consumer in a dedicated shell, run\n  source %q\n' "$work/env.sh"
