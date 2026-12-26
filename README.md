# Streaming SDK

Build a [standalone client](runtime/README.md), a [host](host/README.md) or an extension with this repository. [Tsuki](https://github.com/Nonary/Tsuki) and [Amaterasu](https://github.com/Nonary/Amaterasu) pin a revision as their `sdk` submodule. For a plugin, start with the revision used by its target application.

| Extension | Where to start |
| --- | --- |
| Add plugin management to an existing host | [Host plugin manager](host-plugins/README.md) and [host with its own streaming loop](examples/host-plugins) |
| Add plugin management to an existing client | [Plugin manager](plugins/README.md) and [viewer with its own streaming loop](examples/plugin-only) |
| Complete client, embedded playback or backend CLI | [Client runtime](runtime/README.md) and [standalone player](examples/client) |
| Host permissions, paired routes, session hooks, capture or encoding | [Amaterasu host SDK](host/README.md) and [Rust examples](host/examples) |
| Client rendering, filters, input, sessions, timing or launcher UI | [Client SDK](client/README.md) and [native examples](client/examples) |

The Rust workspaces have independent manifests and lockfiles. The host crate retains its `vibeshine-sdk` name for compatibility. The host plugin manager can run in Amaterasu or another host with its own streaming loop. A viewer plugin runs in the consuming client. Paired extensions should document their wire format and test both ends together.

## Keep your own streaming loop

Pick one operation, such as capture or a video filter. The application can stay
the default, let a decorator call it, or select another provider for future
streams. The [host integration](host-plugins/README.md#wrap-or-replace-a-call)
supports Rust and C/C++ callbacks. The [client integration](plugins/README.md#let-plugins-call-or-replace-an-existing-implementation)
uses the normal provider ABI. The [paired example](examples/host-plugins/README.md#pair-it-with-the-standalone-viewer)
runs independent implementations at both ends of a TCP stream.

## Platforms

| Target | Client | Host |
| --- | --- | --- |
| Linux | SDL OpenGL, VA-API, optional Vulkan and PyroWave | DMA-BUF capture hooks, desktop providers, FFmpeg |
| Windows | DXGI, D3D11 and optional PyroWave DLL | CPU or native frames, desktop providers, FFmpeg |
| macOS | SDL, OpenGL drawing and VideoToolbox | [ScreenCaptureKit, VideoToolbox, system audio and Quartz](modules/host/README.md#macos-desktop-capture), [Keychain](host-plugins/README.md#macos-host-credentials), optional [USB/IP gamepads](modules/usbip/README.md) |
| Android ARM64 | [SDLActivity example](examples/client/android/README.md), OpenGL ES, MediaCodec | [App-authorized frame handoff](host/android.md) and MediaCodec |

Each role has a small consumer with one direct Rust dependency. The [host example](host/examples/standalone) runs a capture loop with synthetic frames and a hook. The [player](examples/client) runs offline or connects to a paired host. Both work without an application checkout. Hardware acceleration depends on the device and codec. The [client guide](runtime/README.md#presentation-and-providers) lists display and decoder limits. See the [host provider matrix](modules/host/README.md) for features the embedding host must supply, including platform permissions and display capture.

Choose individual built-ins and publish signed updates for a single module with the [module guide](modules/README.md).

## Development

Run each suite from this repository root.

```sh
cargo test --manifest-path host/Cargo.toml --workspace --all-features --locked
cargo test --manifest-path host-plugins/Cargo.toml --workspace --all-features --locked
python3 scripts/test-host-plugins.py --c --ffmpeg
cargo test --manifest-path client/Cargo.toml --locked
cargo test --manifest-path plugins/Cargo.toml --workspace --locked
cargo test --manifest-path runtime/Cargo.toml --workspace --locked
cargo run --manifest-path host/examples/standalone/Cargo.toml --locked
cargo run --manifest-path host/examples/standalone/Cargo.toml --locked --example android
cargo run --manifest-path examples/client/Cargo.toml --locked -- sample
sh client/test-headers.sh
```

Publish an SDK commit before updating either application. In each consuming repository, run `git -C sdk fetch origin`, check out the chosen commit inside `sdk`, run the application's tests, then commit the `sdk` pointer. Avoid tracking a moving branch in builds.

The initial host interfaces come from [Amaterasu](https://github.com/Nonary/Amaterasu/tree/d5fe4a77bd558a815d7dc190b45f10696856af2f/vibeshine_sdk). The client interfaces come from [Tsuki](https://github.com/Nonary/Tsuki/tree/cde167a1c1c82ee3c6120756cb953028ddaec7c4). See the [original UI license](client/qml/LICENSE) and [stream compatibility license](client/include/STREAM-COMPAT-LICENSE.txt).
