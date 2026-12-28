#!/bin/sh
set -eu
cd "$(dirname "$0")/../../.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
flags="-std=c11 -Wall -Wextra -Werror -Iclient/include $(pkg-config --cflags sdl3)"
libs=$(pkg-config --libs sdl3)
driver=opengl
if [ "$(uname -s)" = Darwin ]; then
    # Cocoa's SDL OpenGL renderer supplies a compatibility context. The
    # window is hidden and no frame is swapped to the display.
    libs="$libs -framework OpenGL"
else
    export SDL_VIDEODRIVER=offscreen LIBGL_ALWAYS_SOFTWARE=1
    case "${1:-gl}" in
        gl) module=gl ;;
        gles) module=glesv2; driver=opengles2; flags="$flags -DM7_GLES" ;;
        gl21) module=gl; flags="$flags -DM7_GL21"
            # The shaders declare version 120 themselves. A global GLSL
            # override also affects the driver's private shaders at startup.
            export MESA_GL_VERSION_OVERRIDE=2.1 ;;
        *) echo "usage: sh draw-gl.sh [gl|gl21|gles]" >&2; exit 2 ;;
    esac
    flags="$flags $(pkg-config --cflags "$module")"
    libs="$libs $(pkg-config --libs "$module")"
fi
for name in zoom pattern warm split vignette; do
    "${CC:-cc}" $flags -Dm7_get_media_v1="$name" -c "client/examples/draw/$name.c" -o "$work/$name.o"
done
for name in cursor menu; do
    "${CC:-cc}" $flags -Dm7_get_provider_v1="get_$name" -c "client/examples/draw/$name.c" -o "$work/$name.o"
done
"${CC:-cc}" $flags modules/client/draw_gl.c modules/client/tests/draw_gl.c \
    "$work"/*.o -o "$work/test" $libs -lm
SDL_RENDER_DRIVER="$driver" "$work/test"
