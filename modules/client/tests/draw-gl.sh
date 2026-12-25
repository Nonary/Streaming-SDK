#!/bin/sh
set -eu
cd "$(dirname "$0")/../../.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
flags="-std=c11 -Wall -Wextra -Werror -Iclient/include $(pkg-config --cflags sdl2 gl)"
for name in zoom pattern warm split vignette; do
    "${CC:-cc}" $flags -Dm7_get_media_v1="$name" -c "client/examples/draw/$name.c" -o "$work/$name.o"
done
for name in cursor menu; do
    "${CC:-cc}" $flags -Dm7_get_provider_v1="get_$name" -c "client/examples/draw/$name.c" -o "$work/$name.o"
done
"${CC:-cc}" $flags modules/client/draw_gl.c modules/client/tests/draw_gl.c \
    "$work"/*.o -o "$work/test" $(pkg-config --libs sdl2 gl) -lm
SDL_VIDEODRIVER=offscreen SDL_RENDER_DRIVER=opengl LIBGL_ALWAYS_SOFTWARE=1 "$work/test"
