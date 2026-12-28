#!/bin/sh
# Build the example draw plugins and check their pixels offscreen.
# Windows: run from an MSYS2 UCRT64 shell. Linux: needs winegcc and Wine with a
# working D3D11 device, and uses a private prefix. Opens one small window.
set -eu
root=$(cd "$(dirname "$0")/../../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
native=$root/runtime/native
draw=$root/client/examples/draw
flags="-O1 -Wall -Wextra -Werror -I$root/client/include -I$native -I$draw"
if [ "${OS:-}" = Windows_NT ]; then
  cc="${CC:-gcc} -std=c11"; libs="-ld3d11 -ld3dcompiler_47 -ldxguid"; run=
  dll() { $cc $flags -shared "$2" -o "$work/$1.dll" $libs; }
else
  cc="winegcc -std=gnu11 -mno-cygwin -b x86_64-windows"; libs="-ld3d11 -ld3dcompiler -ldxguid"; run=wine
  export WINEPREFIX="${WINEPREFIX:-$work/prefix}" WINEDEBUG="${WINEDEBUG:--all}"
  export WINEDLLOVERRIDES="mscoree=;mshtml=;winemenubuilder.exe="
  dll() { $cc $flags -shared "$2" -o "$work/$1.dll" $libs; }
fi
jobs=
for name in zoom split cursor menu warm vignette; do
  dll "core.video-draw.$name" "$draw/$name.c" & jobs="$jobs $!"
done
dll core.video-source.pattern "$draw/pattern.c" & jobs="$jobs $!"
# The test includes whole presenter headers and uses part of them.
$cc $flags -Wno-unused-function "$native/tests/draw_stage_warp.c" -o "$work/draw-stage.exe" $libs & jobs="$jobs $!"
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
# The whole presenter, with stand-ins for SDL and FFmpeg code. Only their
# headers are needed. On Linux borrow the system's.
if [ "${OS:-}" = Windows_NT ]; then
  headers=$(pkg-config --cflags sdl3 libswscale libavutil)
else
  mkdir "$work/include"
  ln -s "$(pkg-config --variable=includedir sdl3)/SDL3" "$work/include/SDL3"
  for name in libswscale libavutil; do
    ln -s "$(pkg-config --variable=includedir libswscale)/$name" "$work/include/$name"
  done
  headers="-I$work/include -D_Scanf_format_string_impl_="
fi
$cc $flags -Wno-unused-function -DM7_SESSION_HOOKS $headers "$native/tests/dxgi_draw.c" -o "$work/presenter.exe" $libs -ldwrite -lgdi32 -luser32 & jobs="$jobs $!"
for job in $jobs; do wait "$job"; done
cd "$work"
$run ./draw-stage.exe
$run ./draw-stage.exe --ten
$run ./presenter.exe
