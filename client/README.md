# Tsuki client SDK

To build your own viewer, start with the [streaming client runtime](../runtime/README.md). This directory contains the plugin interfaces and [drawing examples](examples/draw/README.md).

The [native headers](include) describe the versioned C interfaces for trusted providers. Keep the ABI version, structure sizes, lifetime rules and operation IDs in the headers. Tsuki loads native providers with the privileges of the viewer.

## Build a filter

From the Streaming SDK root on Linux, build the [levels filter](examples/levels.c) and copy its [binding](examples/video-filter.json) alongside it.

```sh
mkdir -p package/core-plugins
cc -std=c11 -shared -fPIC -O2 -Iclient/include client/examples/levels.c \
  -o package/core-plugins/core.video-filter.levels.so
cp client/examples/video-filter.json package/core-plugins/
```

Place a matching Tsuki backend in `package/` and run `package/moonlight-7 plugins check-media`. See [package selection and lifecycle](https://github.com/Nonary/Tsuki/blob/main/docs/core-plugins.md), [draw examples](examples/draw), [pacing](examples/pacing) and [stream providers](https://github.com/Nonary/Tsuki/blob/main/docs/stream-providers.md). The optional receiver functions in `stream_compat.h` are implemented by Tsuki's stream-compat library.

## Rust and QML

The [tsuki-sdk crate](Cargo.toml) exposes `PresentHook`, `Submission`, `with_present_hook` and the [presentation timing types](src/timing_feed.rs). Add a path dependency on `sdk/client` from a consumer with the SDK submodule at `sdk`.

Import `Moonlight.Ui 1.0 as Ui` in Qt Quick. Set the QML import path to `client/qml` for source previews. Tsuki embeds [elements.qrc](qml/elements.qrc) in the launcher, so packaged scenes can use the same controls. See the [gallery](https://github.com/Nonary/Tsuki/tree/main/examples/providers/gallery).
