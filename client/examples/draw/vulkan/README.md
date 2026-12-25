# Vulkan picture in picture

Build from the SDK root with Vulkan headers installed. Place the client binary
in `package/` and start a PyroWave stream using the built-in Vulkan presenter.

```sh
mkdir -p package/core-plugins
cc -std=c11 -fPIC -shared -O2 -Iclient/include client/examples/draw/vulkan/inset.c \
    -o package/core-plugins/core.video-draw.inset.so
cc -std=c11 -fPIC -shared -O2 -Iclient/include client/examples/draw/pattern.c \
    -o package/core-plugins/core.video-source.pattern.so
cp client/examples/draw/vulkan/video-draw.inset.json client/examples/draw/video-source.pattern.json package/core-plugins/
```

The bottom-right inset should show a green and blue pattern. The plugin
records a blit only when its layer is fresh or the source image changes.
It gets the Vulkan command from the borrowed device and needs no Vulkan
link flags. Other presenters decline this backend-specific example.

See [draw_vulkan.h](../../../include/draw_vulkan.h) for image layouts,
per-slot lifetimes, synchronization and allowed commands. To check the
compositor and load these examples without a window, run
`sh modules/client/tests/draw-vulkan.sh` from the SDK root. This works on
Mesa Lavapipe as well as desktop Vulkan drivers.
