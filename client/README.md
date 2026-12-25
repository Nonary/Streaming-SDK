# Streaming client SDK

For an existing viewer, start with the [standalone plugin manager](../plugins/README.md) and its [external viewer example](../examples/plugin-only). For SDK-managed playback, use the [streaming client runtime](../runtime/README.md). This directory contains the plugin interfaces and [drawing examples](examples/draw/README.md).

The [native headers](include) describe the versioned C interfaces for trusted providers. Keep the ABI version, structure sizes, lifetime rules and operation IDs in the headers. The runtime loads native providers with the privileges of the viewer.

## Build a filter

From the Streaming SDK root on Linux, build the [levels filter](examples/levels.c) and copy its [binding](examples/video-filter.json) alongside it.

```sh
mkdir -p package/core-plugins
cc -std=c11 -shared -fPIC -O2 -Iclient/include client/examples/levels.c \
  -o package/core-plugins/core.video-filter.levels.so
cp client/examples/video-filter.json package/core-plugins/
```

Check the packaged provider with the plugin manager. This command loads the native library and checks its ABI without opening a stream.

```sh
cargo build --manifest-path plugins/Cargo.toml --workspace --locked
plugins/target/debug/streaming-plugin-manager --app-id org.example.viewer \
  --app-version 1.0.0 --bundled-plugins "$PWD/package/core-plugins" plugins check-media
```

See [package selection and lifecycle](https://github.com/Nonary/Tsuki/blob/main/docs/core-plugins.md), [draw examples](examples/draw), [pacing](examples/pacing) and [stream providers](../runtime/stream-providers.md). The optional receiver functions in `stream_compat.h` are implemented by the [stream-compat library](../runtime/streaming).

## Protocol and plugin settings

An application can ship a [client-protocol binding](examples/providers/client-protocol.json) and [declarations](examples/providers/core.client-protocol.example.json). Use the [standalone Python settings client](examples/providers/settings.py) with the SDK companion to read settings or submit an edit with its current revision. The settings client accepts the full player companion or the standalone helper. To edit the filter above, run

```sh
python3 client/examples/providers/settings.py plugins/target/debug/streaming-plugin-manager \
  core.video-filter.levels --app-id org.example.viewer --app-version 1.0.0 \
  --bundled-plugins "$PWD/package/core-plugins" --set strength=10
```

## Rust and QML

The [tsuki-sdk crate](Cargo.toml) exposes `PresentHook`, `Submission`, `with_present_hook` and the [presentation timing types](src/timing_feed.rs). Add a path dependency on `sdk/client` from a consumer with the SDK submodule at `sdk`.

See the [Qt client adapters](qt/README.md) for discovery, libraries and backend processes. Import `Moonlight.Ui 1.0 as Ui` in Qt Quick. Set the QML import path to `client/qml` for source previews. Tsuki embeds [elements.qrc](qml/elements.qrc) in the launcher, so packaged scenes can use the same controls. See the [gallery](https://github.com/Nonary/Tsuki/tree/main/examples/providers/gallery).
