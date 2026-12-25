# Build a streaming client

The `streaming-client` crate owns pairing, session negotiation, transport, audio, input, decoding, presentation and plugin loading. It includes the backend commands Tsuki uses. Your app supplies its identity, UI and preferences. See the [standalone player](../examples/client/src/main.rs) for a complete consumer with [one direct dependency](../examples/client/Cargo.toml).

## Run without an application checkout

From the SDK root on Linux, use a current Rust toolchain, C and C++ compilers, CMake, pkg-config, Python 3, and development packages for OpenSSL, SDL2, OpenGL, FFmpeg (avcodec, avutil and swscale), Opus and FreeType. Install ALSA and Wayland development packages for those integrations. For native PyroWave, install Vulkan headers and a Vulkan driver, qmake6, make, patch, glslc and glslangValidator. See the [Linux CI packages](../.github/workflows/sdk.yml).

```sh
cargo build --manifest-path examples/client/Cargo.toml --locked
examples/client/target/debug/standalone-client play runtime/assets/sweep-720p.h264au
```

The SDK includes [pinned transport and Linux codec sources](vendor/README.md). Set `M7_PYRO_LIB_DIR=''` for a standard-codec build or point it to a prebuilt Linux archive directory. With no override the build selects PyroWave when its native tools are present. Offline Cargo builds need the locked Rust dependencies cached.

## Embed the player

Pin this repository as `sdk` next to your Cargo.toml. Add this dependency and exclude `sdk/runtime` from your workspace if you use workspace globs.

```toml
[dependencies]
streaming-client = { path = "sdk/runtime" }
```

For the full backend, the executable needs only this entry point.

```rust
fn main() -> std::process::ExitCode {
    streaming_client::Application::new("Example Player", "org.example.player")
        .version(env!("CARGO_PKG_VERSION"))
        .main()
}
```

For a custom UI, call `Application::initialize` once on the main thread. Dispatch `Client::worker` before opening the UI so audio subprocesses can exit with the returned status. Native callbacks are process-wide. Keep one client for the process and run one blocking session at a time. Use a stable, app-specific storage ID for pairing and plugin data.

Playback needs exclusive use of the SDL event pump and may shut SDL down when the last context drops. If your UI already owns SDL, run the backend in a child process. Embedded Windows playback inherits the host UI's DPI settings. Use a per-monitor DPI-aware manifest for physical-pixel rendering.

* For GameStream, `probe` returns unverified information. Verify the host ID and fingerprint independently before calling `pair`. Show the PIN from the callback only during pairing. Call `library` after pairing.
* Pass the selected app ID, a `Stream` and a shared stop flag to `stream`. Set the flag from another thread to disconnect. Use `play_fixture` for a local length-prefixed H.264 clip.
* Choose [stats and timing](presentation-timing.md), a signed `SignedFaceMap`, or managed plugins on `Stream`. Signed manifests must explicitly support the target platform. The full CLI also exposes discovery and provider-specific library commands.
* For modular Linux packages include `include!("sdk/runtime/link.rs");` in the executable's build.rs to export the callbacks used by shared libraries. See the [module guide](../modules/README.md).

## Presentation and providers

| Capability | Linux behavior |
| --- | --- |
| [Drawing and sources](../client/examples/draw/README.md) | SDL OpenGL and PyroWave Vulkan compose before the HUD. Use the matching graphics API for each plugin. Software fallback plays without GPU drawing. |
| Desktop input | Interactive layers get their panel events and accepted viewport transforms map the pointer. |
| Stats and timing | SDL and Vulkan support layouts and JSON Lines output with the HUD visible or hidden. X11 supports submission pacing. Only measured display feedback counts as a presentation timestamp. |
| PyroWave | Direct Vulkan is the default. Packaged decoders, CPU filters and renderers can use planar frames. CPU filtering of GPU output requires synchronous readback and upload. |
| Optional pacing and repair | Build and install the SDK's core-vrr and core-repair modules beside the executable as shown in [smoke.sh](../examples/client/smoke.sh). |

A replacement renderer owns final presentation, including any drawing, HUD, pacing and repair. Windows uses DXGI and D3D11 for built-in drawing. See the [provider headers](../client/include).

## Verify on Linux

After building the standalone player above, run from the SDK root. The smoke test uses SDL dummy and Mesa offscreen output. The final command needs Xvfb and xauth or an existing X11 display. The peer is local and synthetic.

```sh
cargo test --manifest-path runtime/Cargo.toml --workspace --locked
sh examples/client/smoke.sh
python3 runtime/check-linux-timing.py examples/client/target/debug/standalone-client
sh modules/client/tests/draw-gl.sh
sh modules/client/tests/draw-vulkan.sh
xvfb-run -a python3 runtime/tests/test-stream-providers.py
```

## Verify on Windows

Use an MSYS2 UCRT64 shell with Rust for the Windows GNU target, GCC, Ninja, CMake, pkg-config, SDL2, FFmpeg, OpenSSL and Opus. The standalone build uses the SDK's bundled transport. The optional Windows PyroWave DLL has a separate [MSVC build](../modules/client/pyro/build.cmd) that uses prebuilt Moonlight Qt codec objects.

Run the graphical checks in a signed-in desktop session. The draw test builds its own plugin DLLs and checks 8-bit and 10-bit rendering, direct plane uploads, redraws, HUD ordering and resize.

```sh
export CMAKE_GENERATOR=Ninja
cargo test --manifest-path runtime/Cargo.toml --workspace --locked
cargo build --manifest-path examples/client/Cargo.toml --locked --release
examples/client/target/release/standalone-client.exe play runtime/assets/sweep-720p.h264au
sh modules/client/tests/draw-d3d11.sh
```
