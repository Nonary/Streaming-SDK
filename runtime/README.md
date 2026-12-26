# Build a streaming client

The `streaming-client` crate owns pairing, session negotiation, transport, audio, input, decoding, presentation and plugin loading. It includes the backend commands Tsuki uses. Your app supplies its identity, UI and preferences. See the [standalone player](../examples/client/src/main.rs) for a complete consumer with [one direct dependency](../examples/client/Cargo.toml).

If your app already handles playback, use the [standalone plugin manager](../plugins/README.md) for discovery, configuration and provider loading. The full runtime exposes this same manager through `Client::plugins()` and registers its built-in providers with it.

To keep an application provider when adopting the player, call `Application::initialize_with_plugins(paths, |manager| { ... })`. Use the [same registration API](../plugins/README.md#let-plugins-call-or-replace-an-existing-implementation) in the callback and return `Ok(())`. Repeat the registration in each worker or launcher process. The player supplies ordinary open requests. Use the standalone manager when an adapter needs a borrowed stream pointer. The [desktop integration test](tests/linked_filter.rs) plays the sample through an application filter and checks the changed pixels in an application renderer.

## Run without an application checkout

From the SDK root on Linux, use a current Rust toolchain, C and C++ compilers, CMake, pkg-config, Python 3, and development packages for OpenSSL, SDL2, OpenGL, FFmpeg (avcodec, avutil and swscale), Opus and FreeType. Install ALSA and Wayland development packages for those integrations. For native PyroWave, install Vulkan headers and a Vulkan driver, qmake6, make, patch, glslc and glslangValidator. See the [Linux CI packages](../.github/workflows/sdk.yml).

```sh
cargo build --manifest-path examples/client/Cargo.toml --locked
examples/client/target/debug/standalone-client sample
examples/client/target/debug/standalone-client play runtime/assets/sweep-720p.h264au
```

`sample` plays 60 H.264 frames from memory. `play` opens the matching file. For either, `SDL_VIDEODRIVER=dummy` allows headless software presentation on the SDL targets. The Windows viewer needs a desktop for DXGI.

The SDK includes [pinned transport and codec sources](vendor/README.md). Set `M7_PYRO_LIB_DIR=''` for a standard-codec build or point it to a prebuilt Linux archive directory. With no override the build selects PyroWave when its native tools are present. Offline Cargo builds need the locked Rust dependencies cached.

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

For a custom UI, call `Application::initialize` once on the main thread. On desktop, dispatch `Client::worker` before opening the UI so audio subprocesses can exit with the returned status. Android runs its audio sink on a worker thread. Native callbacks are process-wide. Keep one client for the process and run one blocking session at a time. Use a stable, app-specific storage ID for pairing and plugin data.

Use `Application::initialize_with_paths(ApplicationPaths { private_data, bundled_plugins })` for explicit storage. Supply absolute, existing directories. The SDK appends the storage ID under `private_data`. Point `bundled_plugins` at the trusted package directory containing native libraries and bindings. Keep it separate from user-writable settings, and pass the same paths on worker startup. For SDLActivity use `initialize_android` from `SDL_main`.

Playback needs exclusive use of the SDL event pump and may shut SDL down when the last context drops. If your UI already owns SDL, run the backend in a child process. Embedded Windows playback inherits the host UI's DPI settings. Use a per-monitor DPI-aware manifest for physical-pixel rendering.

1. Use `Client::browse(timeout)` to get unverified host suggestions. A [host provider](stream-providers.md) can supply them directly or request an IPv4 mDNS lookup of up to five seconds. Use `discover()` for a service name or provider list when your UI owns the browser.
2. Check `host_status` before pairing. Use `pair_host` for interactive authentication and display the PIN only during its callback flow. For GameStream, `probe` returns unverified information. If you have independently checked the host ID and fingerprint, pass them to `pair`.
3. Read `catalog` after pairing. Keep that snapshot and the selected app's opaque ID for `cover` and `stream_app`. A shared stop flag disconnects locally. Only call `quit_app` to end a running app on the host after explicit confirmation.
4. Choose the decoder, audio, desktop and controller settings, filters, [stats and timing](presentation-timing.md) and plugin selection on `Stream`. The typed API and CLI share option validation. A signed filter or face map must support your platform. Use `play_fixture` for a length-prefixed H.264 clip, `play_fixture_with_options` for a file with explicit settings or `play_fixture_bytes` for in-memory access units. [FixtureOptions](src/fixture_options.rs) selects a mode, profile, decoder, post-processing and overlay. Use the CLI's `Client::interrupt_flag()` once, or pass an app-owned `Arc<AtomicBool>`. Setting the flag ends playback locally.

The standalone client accepts `sample`, `play FILE`, `browse`, `browse --resolve`, `status ADDRESS`, `library ADDRESS`, `watch ADDRESS ID` and the backend commands. The [external consumer test](tests/fixtures/consumer.rs) covers a complete session and resume against a local provider. Qt apps can reuse the [launcher adapters](../client/qt/README.md).

For modular Linux packages, the [distribution builder](../modules/README.md) exports the callbacks on your executable. An ordinary Cargo consumer needs no build script.

## Receive DualSense waveform haptics

GameStream negotiates waveform feedback when the primary controller has a PCM output. For automatic USB playback, connect the controller before starting the stream. Windows uses WASAPI and Linux uses ALSA when available. The native renderer sends the left and right actuator samples to channels 3 and 4 of the selected controller's audio device. Ordinary controller feedback remains available when the PCM endpoint cannot open.

To handle the samples in your app, set the stream's `haptics` field. The default callback mode requires a primary PlayStation-family controller. Use `.virtual_pad()` on the output to select a neutral synthetic controller instead. This also works without a native PCM backend. A virtual controller takes the place of physical controller capture for that stream.

```rust
use streaming_client::{HapticsOutput, Stream};

let request = Stream {
    haptics: Some(HapticsOutput::new(|packet| {
        // Copy the borrowed stereo S16LE samples to your output queue.
        let _ = (packet.sequence, packet.samples);
    }).virtual_pad()),
    ..Stream::default()
};
```

The viewer calls the output with up to 240 stereo frames at 48 kHz. Return promptly. Only the newest eight blocks are queued, and blocks older than 40 ms expire. Sequence numbers wrap at 32 bits. For a custom transport, `HapticsPcm::decode` validates a complete `0x5601` payload without the control header. Hosts require both session feature `0x04` and controller capability `0x8000`.

An application can opt into a local diagnostic with `Application::haptics_probe_from_env("MY_APP_HAPTICS_PROBE")`. Setting that variable to `1` selects the virtual pad and prints packet, nonzero packet and frame counts, including frames active on each side, overlap and the first active side. Explicit stream outputs take precedence. The diagnostic measures delivery to the viewer. It does not exercise physical actuators.

## Forward a selected USB device

`Application::usbip_from_env("MY_APP_USBIP_DEVICE")` enables a local opt-in for the built-in GameStream session. Leave the variable unset to keep forwarding off. Set it only for the intended process. A value applies to every matching session in that process.

Use exactly `IPv4:port,local_port,bus_id,vid:pid`, for example `192.0.2.3:47989,3240,1-2.3,054c:0ce6`. The first address must match the paired host's GameStream **HTTP** endpoint including its port. Both ports are decimal numbers from 1 to 65535. The local exporter must already serve the selected device on IPv4 loopback. Use its exact bus ID (1–31 ASCII letters, digits, dots, underscores, colons or hyphens) and four hexadecimal digits per USB vendor and product ID. No spaces or wildcards.

After the session connects, the SDK asks the paired host to accept the IDs over a separate pinned mutual TLS connection. The [USB/IP forwarder](../modules/usbip/README.md) connects only to the local exporter. A refused or failed export leaves playback running. Disconnecting closes the tunnel. The SDK does not bind devices to OS drivers or change SDL controller mappings. When exporting a gamepad, give the exporter exclusive access before launching the client and leave forced virtual controllers off to avoid duplicate input.

## Presentation and providers

The built-in player handles H.264, HEVC and AV1 when enabled in FFmpeg. `--decoder=software` selects CPU decoding. `--decoder=hardware` requires a compatible hardware decoder, including when a packaged decoder is selected. Automatic selection allows software recovery on a fresh keyframe.

| Platform | Client media path |
| --- | --- |
| Linux | Use `--vaapi` to try render nodes or `--vaapi=/dev/dri/renderD128` to select one. Combine with `--profile=hevc` or `--profile=av1`, or leave the local fixture at H.264. Add `--decoder=hardware` to forbid software fallback. Normal automatic playback leaves VA-API opt-in. |
| Windows | DXGI and D3D11 handle fullscreen and windowed video and drawing. Use the optional DLL below for PyroWave. |
| macOS | VideoToolbox is available for compatible streams. The SDL compositor uses an OpenGL 2.1 context for drawing. |
| Android | MediaCodec decoding needs an attached JVM and a supported device. Draw plugins use OpenGL ES 3.0. The application owns its activity and permissions. |

SDL's built-in texture accepts 8-bit 4:2:0. Linux builds with Vulkan preserve 10-bit and 4:4:4 through filtering and upload. They can output HDR10 on compatible surfaces or tone map PQ to SDR. Other SDL builds need a compatible `video-render/1` provider for these formats. The GPU API and package platform must match the target. The SDK does not relabel signed packages for another OS.

| Capability | Linux behavior |
| --- | --- |
| [Drawing and sources](../client/examples/draw/README.md) | SDL OpenGL and PyroWave Vulkan compose before the HUD. Use the matching graphics API for each plugin. Software fallback plays without GPU drawing. |
| Desktop input | Interactive layers get their panel events and accepted viewport transforms map the pointer. |
| Stats and timing | SDL and Vulkan support layouts and JSON Lines output with the HUD visible or hidden. X11 supports submission pacing. Only measured display feedback counts as a presentation timestamp. |
| PyroWave | Direct Vulkan is the default. Packaged decoders, CPU filters and renderers can use planar frames. CPU filtering of GPU output requires synchronous readback and upload. |
| Optional pacing and repair | Build and install the SDK's core-vrr and core-repair modules beside the executable as shown in [smoke.sh](../examples/client/smoke.sh). |

Use `--wayland-feedback` to log actual compositor callbacks. The client reuses an existing pacing or timing subscription. A missing callback stays unmeasured. Use `--timing-feed=NEW-FILE` for the JSON Lines feed and `--trace-dir=ABSOLUTE-DIRECTORY` for diagnostics. Linux PyroWave builds also run SDR decoder calibration. HDR recommendations require the Windows display probe.

A replacement renderer owns final presentation, including any drawing, HUD, pacing and repair. The runtime rejects incompatible timing feeds and stats layouts. See the [provider headers](../client/include).

## Verify on Linux

After building the standalone player above, run from the SDK root. The smoke test uses SDL dummy and Mesa offscreen output. The final command needs Xvfb and xauth or an existing X11 display. The peer is local and synthetic.

```sh
cargo test --manifest-path runtime/Cargo.toml --workspace --locked
sh examples/client/smoke.sh
python3 runtime/check-linux-timing.py examples/client/target/debug/standalone-client
sh modules/client/tests/draw-gl.sh
sh modules/client/tests/draw-vulkan.sh
python3 -B runtime/tests/test-client-protocol.py
python3 -B runtime/tests/test-media-providers.py
xvfb-run -a python3 -B runtime/tests/test-sdk-cases.py
```

The [native checks and replay tools](../scripts/README.md) cover the public C interface, SDL HUD, input, Wayland and VRR scheduling without an application checkout.

The [paired playback check](tests/check-live-video.sh) runs a separate local Vibeshine host over loopback, two private X11 displays and a disposable profile. It requires the tools listed in the script. Use `bash runtime/tests/check-live-video.sh --embedded` for the public `watch` API. Run separately with `--audio` for channel checks, `--resume-status` for retained sessions or `--vaapi-recovery` for the specified Intel render node.

## Verify on macOS

With Xcode command-line tools and Rust installed, use Homebrew for CMake, pkg-config, OpenSSL 3, SDL2, FFmpeg, Opus and FreeType. The hardware check needs a compatible VideoToolbox device.

```sh
export PATH="$(brew --prefix openssl@3)/bin:$PATH"
export DYLD_FALLBACK_LIBRARY_PATH="$(brew --prefix)/lib:/usr/local/lib:/usr/lib"
cargo test --manifest-path runtime/Cargo.toml --workspace --locked
cargo build --manifest-path examples/client/Cargo.toml --locked
player=examples/client/target/debug/standalone-client
SDL_VIDEODRIVER=dummy "$player" sample
sh modules/client/tests/draw-gl.sh
sh modules/client/tests/decode-hardware.sh "$player"
python3 -B runtime/tests/test-client-protocol.py
```

On an unlocked Mac, run `python3 -B runtime/tests/test-sdk-cases.py` to include the interactive provider tests. The suite opens temporary app bundles through Launch Services. Leave the test windows focused for the keyboard mapper and simulated controller feedback checks. No physical controller or paired host is required.

## Verify on Android

Build the [ARM64 dependencies](android/README.md), then package the [offline client](../examples/client/android/README.md). A headless process can test software decoding and synthetic providers. An activity and physical device are needed to qualify the surface, hardware decoder, audio, controller input and app lifecycle.

## Verify on Windows

Use an MSYS2 UCRT64 shell with Rust for the Windows GNU target, GCC, Ninja, CMake, pkg-config, SDL2, FFmpeg, OpenSSL and Opus. The standalone build uses the SDK's bundled transport. The optional Windows PyroWave DLL has a separate [MSVC build](../modules/client/pyro/build.cmd). It compiles the bundled codec, framing and compression with x64 MSVC, nmake and Qt 6 qmake. Run these commands in a 64-bit Developer Command Prompt. Set `M7_QMAKE` to the MSVC qmake executable if needed. Outside a Developer Command Prompt set `M7_VCVARS64` to the path of `vcvars64.bat`. The encoder and renderer checks need a Vulkan driver.

```bat
call modules\client\pyro\build.cmd
call modules\client\pyro\test-renderer.cmd
```

Copy `modules\client\pyro\moonlight7-pyro.dll` beside the executable for PyroWave playback.

Run the graphical checks in a signed-in desktop session. The draw test builds its own plugin DLLs and checks 8-bit and 10-bit rendering, direct plane uploads, redraws, HUD ordering and resize.

```sh
export CMAKE_GENERATOR=Ninja
# Link Rust and the native transport to the same UCRT64 OpenSSL DLLs.
export OPENSSL_STATIC=0
cargo test --manifest-path runtime/Cargo.toml --workspace --locked
cargo build --manifest-path examples/client/Cargo.toml --locked --release
examples/client/target/release/standalone-client.exe play runtime/assets/sweep-720p.h264au
sh modules/client/tests/draw-d3d11.sh
```
