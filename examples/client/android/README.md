# Standalone Android player

This example builds the same [single-dependency crate](../Cargo.toml) as the desktop player. SDLActivity calls [`SDL_main`](main.rs), which initializes the SDK with the app's private files directory, plays 60 H.264 frames from memory and returns. The offline example requests no permissions and includes no host or pairing data.

## Build an unsigned APK

On Linux x86-64, prepare the [native dependencies](../../../runtime/android/README.md) and the Rust `aarch64-linux-android` target. Use a JDK with `javac` and `jar` on PATH. Set `ANDROID_HOME` to an Android SDK with platform 35 and Build Tools 35.0.0. Set `ANDROID_NDK_HOME` to the NDK. From the SDK root, run

```bash
deps=$(mktemp -d)
bash runtime/android/build-deps.sh "$deps"
source "$deps/env.sh"
bash examples/client/android/build-apk.sh "$deps/standalone-unsigned.apk"
```

If you already built the dependencies, reuse their `env.sh`. `ANDROID_API` sets the minimum API when building the dependencies and is carried through to the APK. The default is 26 and the example targets 35. The build checks the packaged manifest and 16 KiB ZIP alignment. It leaves signing and installation to the app owner.

## Embed in an app

Include the SDL Java sources and native libraries from the same build. Call `Application::initialize_android` from SDL's main thread. Pass `None` for the built-in providers, or the absolute path of an app-owned native plugin bundle. Choose a unique app ID and keep a single client alive for each process. Call `play_fixture_bytes` for an asset or use the [paired session API](../../../runtime/README.md#embed-the-player) for a real host. A networked player must declare its own network permissions. Keep an app-owned stop flag for session teardown.

A native loader check cannot exercise Android's activity lifecycle. On a device, verify the moving pattern, app exit, restart and background transitions. Test audio and gamepads in a live session. For screen sharing from Android, use the separate [host integration](../../../host/android.md).
