# Draw on a stream

Build these examples from the SDK root. Use a disposable package directory
with the standalone executable or an application using the SDK runtime.
The linked SDL renderer needs desktop OpenGL 3.3 or newer.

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
F8 for the menu. Warm colours can run alone or under Vignette. On Windows,
compile the same sources for D3D11 and link the D3D11 and shader compiler
libraries.

Zoom and Pattern work without any graphics API. The other examples select
OpenGL or D3D11 at build time and check the actual backend in `open`. A plugin
that records Vulkan commands must use the [Vulkan handles](../../include/draw_vulkan.h).
See the [Vulkan inset example](vulkan/README.md) for a layer with a source.
The [draw header](../../include/draw_provider.h) describes callback lifetimes
and the borrowed GL handles. Check the backend before dereferencing them.

Run `sh modules/client/tests/draw-gl.sh` on Linux with SDL2, pkg-config and
Mesa software OpenGL to check the actual pixels of all seven examples in
an offscreen window.
