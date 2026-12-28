# Android native dependencies

Build the ARM64 libraries for the [client runtime](../README.md) on Linux
x86-64. Use an installed Android NDK (tested with r27), a recent Rust
toolchain with the `aarch64-linux-android` standard library, Bash, GCC,
CMake, Ninja, Make, Perl, Python 3, pkg-config, curl, GNU tar, xz and
coreutils. Set `ANDROID_NDK_HOME` to the NDK directory.

From the SDK root, use a fresh output directory outside the checkout.
Choose paths without spaces for the NDK and the build. The default is
`arm64-v8a` with API 26. Set `ANDROID_API` for a later minimum and `JOBS`
for build parallelism.

```bash
deps=$(mktemp -d)
bash runtime/android/build-deps.sh "$deps"
(
    source "$deps/env.sh"
    cargo build --target aarch64-linux-android --locked --manifest-path examples/client/Cargo.toml
)
```

The helper verifies SHA-256 for all archives, checks the selected FFmpeg
codecs, links a native probe and checks library names and 16 KiB ELF
alignment. Set
`STREAMING_ANDROID_CACHE` to a directory of the pinned archives for
offline builds or to share downloads between build directories. Cargo
dependencies have their own cache.

## App packaging

Source `env.sh` in a dedicated Bash shell for each Android build. It
configures the cross-compiler, linker, OpenSSL, pkg-config and CMake.
The standalone command above builds an Android executable for testing.
The [offline example](../../examples/client/android/README.md) includes an Android entry point, builds a native library and packages the matching SDL Java code.

| Variable | Contents |
| --- | --- |
| `STREAMING_ANDROID_PREFIX` | ARM64 headers, static archives, shared libraries and pkg-config files |
| `STREAMING_ANDROID_JNILIBS` | Gradle JNI library source directory containing `arm64-v8a/` with SDL 3, FFmpeg and one copy of the NDK C++ runtime |
| `STREAMING_SDL_JAVA` | Java source directory for the matching SDL 3 release |

Include those Java and JNI source directories in your Android app
alongside your app library. Use one copy of `libc++_shared.so` across
the package. Keep the extracted upstream sources and notices under
`$deps/src` with your dependency records.

The FFmpeg build enables software H.264, HEVC and AV1 decoding (dav1d)
and the corresponding Android MediaCodec encoders and decoders.
H.264 and HEVC metadata filters preserve dimensions such as 1920×1080
when MediaCodec needs padded frames. Hardware support depends on the
device, profile and output format. Live playback needs an SDLActivity.
For a headless software fixture, set `SDL_VIDEODRIVER=dummy`.
