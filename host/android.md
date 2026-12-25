# Android host frames

Use [`stream::android::capture_session`](src/stream/android.rs) to pass
the latest app-supplied `RGBA_8888` image to the host's capture hooks.
The adapter reads a slice in the calling process and returns an owned
`EncoderFrame::Cpu` (Android's `session::CaptureFrame`). It has no JNI,
display, network, permission or service dependency.

## The app owns the projection

1. Start from a visible user action. Ask for [MediaProjection consent](https://developer.android.com/media/grow/media-projection#user-consent)
   with `createScreenCaptureIntent()` for **every session**. If the user
   cancels, stop. Use each authorization for one projection and one
   `createVirtualDisplay()` call. Never save or replay the consent result.
2. Follow the [media projection foreground service requirements](https://developer.android.com/develop/background-work/services/fgs/service-types#media-projection).
   Declare the `mediaProjection` service type and the required permissions,
   including `FOREGROUND_SERVICE` and `FOREGROUND_SERVICE_MEDIA_PROJECTION`
   for current targets. After consent, bring the service to the foreground
   with a visible notification before calling `getMediaProjection()`.
3. Register `MediaProjection.Callback.onStop()` before creating the virtual
   display. Route the approved content to the app's `ImageReader` surface.
   Respect the user's choice of window or screen. Resize the existing
   virtual display and update the surface when the shared area changes.
4. Call `sender.close()` immediately on stop, failure and in `onStop()`.
   Offer a stop action that also calls `MediaProjection.stop()`. Stop
   downstream delivery and discard frames already handed to the host.
   Detach the listener and let in-flight callbacks finish before releasing
   their images, the virtual display, surface and reader. Stop the foreground
   service and update the UI. Make cleanup safe to call twice.

## Connect the image callback to the host

After each authorization, use a fresh pair with the host's provider scope
and capture hooks.

```rust
let (sender, provider) = vibeshine_sdk::stream::android::capture_session(&scope.context());
let mut capture = hooks.wrap(provider);
```

Keep the sender in the image listener. Submit images in callback order with
`sender.submit(layout, bytes, sequence, timestamp_ns)`. `Submission::Queued`
fills an empty slot. `Submission::Replaced` supersedes an unread frame so
a slow consumer never accumulates a backlog. Invalid input leaves a valid
pending frame in place.

Polling `CaptureProvider::capture` returns `Ok(Some(frame))` once per
delivered image or `Ok(None)` while idle. Closing the sender, dropping
either end or cleaning up the provider permanently discards pending images.
Late submissions and subsequent polls fail with `EncoderErrorKind::Unavailable`.
The provider explains this local failure to the host, which owns stream
policy. Starting again requires fresh consent and a new pair.

## Import one frame

Acquire a recent image with [`ImageReader.acquireLatestImage()`](https://developer.android.com/reference/android/media/ImageReader#acquireLatestImage()).
Treat a missing image as idle. While the image remains open, check the format,
crop and dimensions, then pass the first visible pixel and the valid bytes
remaining in the [plane buffer](https://developer.android.com/reference/android/media/Image.Plane).
Use the plane's **byte** strides and visible width and height. Check signed
platform values before converting them to unsigned Rust fields. Map the
[image timestamp](https://developer.android.com/reference/android/media/Image#getTimestamp())
to the same monotonic nanosecond clock as the host. Pass `None` for color
metadata if the source color space and range are unknown.

For direct conversion without a provider, call
`layout.frame(bytes, sequence, timestamp_ns)`. Both paths copy a borrowed slice
once into tight RGBA rows. An owned, packed Rust `Vec<u8>` can move directly
into the frame. Padding is discarded, including after the final visible
pixel. The converter preserves channel order, alpha and color metadata.
It returns `EncoderErrorKind::InvalidInput` for overlapping or incomplete
rows and checked arithmetic overflow. Close each image in a `finally` block
or equivalent guard on both success and failure. The returned frame owns
all its pixels, so the encoder can consume it after the image closes.

When probing an encoder, use `FrameKind::Cpu(PixelFormat::Rgba8)` as the
input kind. See the [MediaCodec and provider matrix](../modules/host/README.md)
for optional native encoding dependencies and device checks.

## Run without a display

The [standalone example](examples/standalone/examples/android.rs) uses two
synthetic rows with padding omitted after the final pixel. It checks the
owned frame through a capture hook, polls the idle slot and closes the session.
From the SDK root
these commands run locally without projection permission or an Android device.

```sh
cargo run --manifest-path host/examples/standalone/Cargo.toml --example android --locked --offline
cargo test --manifest-path host/Cargo.toml --test android_capture --test platform_capture --locked --offline
```

With an Android NDK linker, Rust target and test runner configured, add
`--target aarch64-linux-android` to each command to exercise Android binaries.

For release builds, check [Android's 16 KiB page size guidance](https://developer.android.com/guide/practices/page-sizes).
NDK r28 and later use compatible ELF alignment by default. With r27, pass
both linker options when configuring a standalone Rust toolchain.

```sh
flags="-C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,-z,common-page-size=16384"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="${CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS:+$CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS }$flags"
cargo build --manifest-path host/examples/standalone/Cargo.toml --example android --release --locked --target aarch64-linux-android
```

Verify the alignment of every native library and the final app package
before testing on a 16 KiB device.
