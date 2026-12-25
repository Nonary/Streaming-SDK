# Host providers

The [host SDK](../../host/README.md) defines the contracts. Select individual
crates under `modules/host` for implementations. Each host decides which
providers to register, which services to grant and how to recover from failure.

| Capability | Linux | Windows | macOS | Android |
| --- | --- | --- | --- | --- |
| [Apollo](apollo-compat), [remote sessions](remote-sessions), [layer tests](layers) | Linked | Linked | Linked | Linked |
| [FFmpeg encoder](encode) | NVENC, VA-API, Vulkan | Quick Sync, AMD, Media Foundation | VideoToolbox | MediaCodec |
| [PyroWave](encode-pyrowave) and [TrueHDR](encode-truehdr) | Native providers | Native providers, Auto HDR | App provider | App provider |
| [Display management](display-engine) and [capture](virtual-screen) | Virtual Screen and DRM | Display management, app capture | [ScreenCaptureKit](#macos-desktop-capture) or app capture | [App projection and SDK frame import](../../host/android.md) |
| [Desktop audio](audio) | Pulse monitor | WASAPI loopback | ScreenCaptureKit, macOS 13+ | App provider |
| [Input packets](input-devices) | Decode and uinput | Decode and SendInput | [Quartz keyboard and mouse](input-devices/README.md) | Decode, app delivery |
| [Clipboard text](desktop-clipboard) | Wayland, X11 or Plasma | Native x64 | pbcopy and pbpaste | App provider |
| [Steam library](steam-library) | Desktop | Desktop | Desktop | Explicit library roots only |

**App provider** means the embedding host supplies the implementation.
The SDK also offers native NVENC on 64-bit Linux and Windows. FFmpeg can
use software encoders when the linked build includes them. Enumerate
candidates and probe the exact input, output and device before opening a
session. A hardware candidate identifies an encoder family. Driver and
device capabilities determine which implementation actually runs.

FFmpeg builds use pkg-config entries for `libavcodec`, `libavutil` and
`libswscale`. Use Xcode command-line tools for CoreVideo on macOS and a
C++20 compiler for the Windows HDR helper. Linux display management needs
C++23. Desktop audio uses `parec` and `libopus.so.0` on Linux, and
`libopus-0.dll` on Windows. The clipboard service requires separate host
grants for reading and writing. Its macOS helper uses fixed system paths
and bounded UTF-8 pipes in the user's desktop session.

## Android encoder example

The [example](encode/examples/android-encoder.rs) converts a synthetic padded
`RGBA_8888` plane, qualifies the encoder by independently decoding a generated
keyframe, then drains all 16 pictures and verifies their sequences and timestamps.
It needs no screen capture permission. For live frames, use the [ImageReader
guide](../../host/android.md).

From the SDK root, use the [Android build environment](../../runtime/android/README.md)
to prepare `$deps/env.sh`. In that shell, run

```bash
source "$deps/env.sh"
cargo build --manifest-path modules/Cargo.toml --target aarch64-linux-android \
  --locked -p vibeshine-encode --no-default-features --features ffmpeg \
  --example android-encoder
```

Run `modules/target/aarch64-linux-android/debug/examples/android-encoder`
on an ARM64 Android device with Binder and matching FFmpeg libraries.
For custom FFmpeg builds, include the `h264_metadata` and `hevc_metadata`
bitstream filters. FFmpeg uses them to crop padded pictures, including
1080p. For a desktop check with libx264, use `cargo run` and omit `--target aarch64-linux-android`.

Select `mediacodec` for Android NDK encoding. The route accepts CPU frames
and produces 8-bit 4:2:0 H.264, HEVC or AV1 when available. It uses NV12
input buffers and requests constant bitrate with a one-second keyframe
interval. Immediate refresh requests return `ControlResult::Reopen` with
an explanation. The host can reopen or wait for a periodic keyframe.

## macOS desktop capture

Enable the `capture` feature of `vibeshine-display-engine`. Build with Apple
SDK headers for ScreenCaptureKit. Its runtime requirements are macOS 12.3
or later and the app’s Screen Recording grant. `has_screen_capture_access()`
checks the existing grant without prompting. The app controls consent.

1. Use `macos::active_outputs()` for a display picker.
   Pin `macos::CaptureOutput::select(Some(display_id))` or select the main
   display with `None`. An unavailable explicit ID fails without switching
   displays.
2. On the capture worker, call `MacCapture::open_pinned(&output, width,
   height, fps, context)`. Use even dimensions from 2 to 8192 and a positive
   frame rate. `MacCapture::input()` returns the VideoToolbox input format.
3. Poll the normal `CaptureProvider` interface. The newest unread frame is
   a retained NV12 Core Video buffer with BT.709 limited range. An unchanged
   desktop may return `None`. Release the source on its worker. Outstanding
   encoder leases keep their images alive independently.

To [wrap or replace](../../host-plugins/README.md#wrap-or-replace-a-call)
an existing source, call `open_capture_for` with the pinned request and open
the built-in or application provider inside the owner closure. Permission
checks for that provider belong inside the closure too. An alternate source
can run without ever starting ScreenCaptureKit.

For continuous delivery, the [desktop session helpers](../../host-plugins/README.md#desktop-sessions)
can handle idle capture, delayed encoder output and source reopens. Use
`macos::capture_clock_ns` when comparing capture timestamps with host time.

The [audio provider](audio/src/macos.rs) needs macOS 13+, Screen Recording
permission and `libopus.0.dylib` in `Contents/Frameworks` or Homebrew.
It delivers the stereo system mix and does not access the microphone.
The [input provider](input-devices/README.md) requires separate Accessibility
permission. Hosts can use the [Keychain store](../../host-plugins/README.md#macos-host-credentials)
without linking any capture, audio or input implementation.

For macOS tests, the optional `test-capture` feature supplies
`MacCapture::test_pattern`. It sends one generated NV12 IOSurface through
the same sample receiver without reading the screen. Keep that feature in
development dependencies.
