#!/bin/sh
# From the SDK root after building streaming-plugins-c.
set -eu
if [ "$#" -lt 1 ] || [ "$#" -gt 2 ] || [ ! -f "$1" ]; then
    echo "usage: sh modules/client/tests/plugin-draw.sh path/to/libstreaming_plugins.so [gl|gl21|gles]" >&2
    exit 2
fi
libdir=$(cd "$(dirname "$1")" && pwd)
lib="$libdir/$(basename "$1")"
cd "$(dirname "$0")/../../.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
work=$(cd "$work" && pwd -P)
package="$work/package"
mkdir -m 700 "$work/data" "$work/empty" "$package"
unset STREAMING_MODULES
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
flags="-std=c11 -Wall -Wextra -Werror -Iclient/include $(pkg-config --cflags sdl3)"
libs=$(pkg-config --libs sdl3)
driver=opengl
if [ "$(uname -s)" = Darwin ]; then
    libs="$libs -framework OpenGL"
    ext=dylib
    shared=-dynamiclib
else
    ext=so
    shared=-shared
    export SDL_VIDEODRIVER=offscreen LIBGL_ALWAYS_SOFTWARE=1
    case "${2:-gl}" in
        gl) module=gl ;;
        gl21) module=gl; flags="$flags -DM7_GL21"; export MESA_GL_VERSION_OVERRIDE=2.1 ;;
        gles) module=glesv2; driver=opengles2; flags="$flags -DM7_GLES" ;;
        *) echo "unknown GL profile" >&2; exit 2 ;;
    esac
    flags="$flags $(pkg-config --cflags "$module")"
    libs="$libs $(pkg-config --libs "$module")"
fi
for name in warm zoom split pattern; do
    slot=video-draw
    if [ "$name" = pattern ]; then slot=video-source; fi
    "${CC:-cc}" $flags -fPIC "$shared" "client/examples/draw/$name.c" $libs -o "$package/core.$slot.$name.$ext"
    cp "client/examples/draw/$slot.$name.json" "$package/"
done
test=modules/client/tests/plugin_draw.c
"${CC:-cc}" $flags -fPIC "$shared" -DFAIL_EFFECT "$test" -o "$package/core.video-draw.fail.$ext"
cat > "$package/video-draw.fail.json" <<'JSON'
{"id":"core.video-draw.fail","contract":"video-draw/2","name":"Fail once","version":"1.0.0",
 "claims":{"picture.effect":"stackable"},
 "dependencies":{"https://github.com/Nonary/Streaming-SDK/blob/main/client/examples/draw/video-draw.warm.json":"^1"}}
JSON
"${CC:-cc}" $flags modules/client/plugin_draw.c modules/client/draw_gl.c "$test" "$lib" \
    -Xlinker -rpath -Xlinker "$libdir" $libs -lm -o "$work/test"
SDL_RENDER_DRIVER="$driver" "$work/test" "$work/data" "$work/empty" "$package"
