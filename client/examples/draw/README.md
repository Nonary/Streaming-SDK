# Draw on a stream

Build these examples from the SDK root. Use a disposable package directory
with the standalone executable or an application using the SDK runtime.
Build a plugin for the context your client supplies. The example checks
the backend in `open` before using any graphics handles.

| Target | Draw backend | Build settings |
| --- | --- | --- |
| Linux SDL 3 | `M7_DRAW_OPENGL`, desktop OpenGL 3.3+ | Link `-lGL` |
| macOS SDL 3 | `M7_DRAW_GL21`, OpenGL 2.1 with framebuffer objects | Use `-dynamiclib -framework OpenGL` and a `.dylib` filename |
| Android | `M7_DRAW_GLES`, OpenGL ES 3.0+ | Use the NDK compiler for the app's ABI and link `-lGLESv3` |
| Windows | `M7_DRAW_D3D11` | Link D3D11 and D3DCompiler |

An application providing a macOS core context can build these examples
with `-DM7_GL_CORE` for `M7_DRAW_OPENGL`. Zoom and Pattern work without any
graphics API. For a Vulkan layer, see the [inset example](vulkan/README.md).

## Linux package

```sh
mkdir -p package/core-plugins
examples=client/examples/draw
for name in zoom warm vignette split cursor menu; do
    cc -std=c11 -O2 -shared -fPIC -Iclient/include "$examples/$name.c" -lGL \
        -o "package/core-plugins/core.video-draw.$name.so"
    cp "$examples/video-draw.$name.json" package/core-plugins/
done
cc -std=c11 -O2 -shared -fPIC -Iclient/include "$examples/pattern.c" \
    -o package/core-plugins/core.video-source.pattern.so
cp "$examples"/desktop-input.*.json "$examples"/video-source.pattern.json package/core-plugins/
```

Keep just the bindings and libraries you want. The split example uses the
pattern source, and the cursor and menu each use a matching desktop-input
binding in the same library. Use absolute mouse mode for the cursor. Press
F8 for the menu. Warm colours and Vignette both declare `picture.effect`
as stackable. Vignette can run alone, and its optional dependency on Warm
colours ensures that Warm colours runs first when both are installed. The
[draw header](../../include/draw_provider.h) describes callback lifetimes
and borrowed handles.

On Linux and Windows, native draw providers run inside the application.
Only enable them for code you trust. For a single CLI test, prefix the
viewer command with `M7_CORE_SANDBOX=off`.

## Verification

Run `sh client/test-headers.sh --draw` with `CC` and `CXX` set to the target
compilers to check the public interfaces and examples. On Linux with SDL 3,
pkg-config and Mesa, run the pixel checks for all seven examples offscreen.

```sh
sh modules/client/tests/draw-gl.sh gl
sh modules/client/tests/draw-gl.sh gl21
sh modules/client/tests/draw-gl.sh gles
```
