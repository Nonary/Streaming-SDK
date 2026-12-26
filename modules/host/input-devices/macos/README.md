# Bundle macOS controller support

Use this step when building any macOS host that uses the SDK's
[USB/IP gamepad provider](../../../usbip/README.md). A single app can
carry the signed USB receiver, the CoreAudio haptics driver, the channel
test and the [controller component notices](SOURCES.md). The receiver and
driver require macOS 14 or later. Prepare the host's executable and
`Contents/Info.plist` first. Build on the target architecture with Xcode
command line tools.

From this directory, before signing the outer app, run

```sh
cache="$HOME/Library/Caches/Streaming-SDK/controllers"
bash bundle.sh "$app" "$cache"
bash verify.sh "$app"
```

Use a fresh staging app and a cache outside the app. For distribution,
set `SIGN_IDENTITY` to your Developer ID Application identity for the SDK
driver and diagnostic. Local builds default to ad hoc signing. Sign
the host's own code and outer bundle in inside-out order. Preserve the
original receiver signature, team and entitlement. Avoid recursive signing
with `--deep`. Run `verify.sh` again and verify the final app with
`codesign --verify --deep --strict "$app"` before notarizing and packaging.

## What ships

- `Contents/Helpers/USBIP Client.app` is the original MacUSBIP app.
  The SDK finds this signed receiver in the host bundle and invokes its
  attachment CLI over loopback. That satisfies the receiver dependency
  without a second copy in Applications. No system-wide sharing daemon is
  needed for controller emulation.
- `Contents/Resources/Controllers/` includes the StreamingHaptics driver,
  `manage.sh` and `notices/`. Keep this directory and its license files
  intact. The build does not install anything, change permissions in
  System Settings or restart audio services.
- `Contents/Helpers/dualsense-check` exercises the four-channel output
  through CoreAudio. A missing audio driver leaves HID controls available.

The receiver must pass the same signing requirement at build and runtime.
The host operator can opt into native waveform playback with a separate
one-time local administrator approval. Use these commands with `app` set
to the installed host app's path

```sh
controllers="$app/Contents/Resources/Controllers"
bash "$controllers/manage.sh" check "$controllers"
bash "$controllers/manage.sh" install "$controllers"
```

During a waveform-capable session, use
`"$app/Contents/Helpers/dualsense-check" --play`. Before removing or
replacing the installed driver, use the matching app build and run
`bash "$controllers/manage.sh" remove "$controllers"`. Installation and
removal briefly restart CoreAudio. See the [driver guide](hal/README.md)
for routing, diagnostics and lifecycle.

## Reproducible inputs

The build downloads these three SHA-256 pinned inputs on a cold cache.
The [pins and upstream URLs](assets.sh) are shared by online and offline
builds. Prepopulate the cache using these filenames or provide absolute
paths in the corresponding environment variables. Set
`STREAMING_CONTROLLER_OFFLINE=1` to disallow downloads.

| Cache file | Explicit archive path | Use |
| --- | --- | --- |
| `MacUSBIP-0.1.58.zip` | `SDK_MACUSBIP_ZIP` | Upstream `MacUSBIP-0.1.58-app.zip` |
| `MacUSBIP-0.1.58.tar.gz` | `SDK_MACUSBIP_SOURCE_ARCHIVE` | BSD license and full third-party notices |
| `libASPL-3.1.2.tar.gz` | `SDK_LIBASPL_ARCHIVE` | SDK driver dependency and licenses |

Run `bash test-bundle.sh "$cache"` to verify offline inputs, notice
extraction and rejection of invalid staging paths and corrupted archives.
On macOS this also builds and verifies a disposable host's payload.
The tests neither install a driver nor start a receiver.

## Test the bundled receiver

On an idle Mac, from this directory, run

```sh
bash test-profiles.sh "$app/Contents/Helpers/USBIP Client.app"
```

The SDK example supplies mapped SDL snapshots for six virtual devices.
An independent IOKit observer checks each test serial, button press, release
and removal and sends a motor command to the synthetic device. The example
checks the resulting rumble values. This takes about 30 seconds and requires
Rust, Python 3 and the command line tools. It does not install the audio
driver, capture the screen, or forward a physical device. A game may use
a different controller API, so verify its mappings separately.

For a game-facing input test, run the script again with `--sdl` before the
receiver path and no other gamepads connected. This needs pkg-config and
SDL3 with native Steam Controller support (tested with 3.4.18). It checks
the reported controller types, South, both left-stick axes, the left trigger
and a return to neutral before each detach. For both Xbox models, SDL
requests three timed patterns and the SDK checks low, high, both and each
stop at the receiver. For DualShock 4, DualSense, Switch Pro and Steam,
SDL checks both directions on all gyro axes and the acceleration vector.
The HID test verifies motor packets independently of SDL. See the
[macOS controller options](../../../usbip/README.md#xbox-rumble-and-native-motion-on-macos)
for the Apple GameController setting and sensor units.

To exercise disconnects while an SDL game is still reading the controller,
use the hotplug mode. It keeps the handle and sensors open until SDL
reports removal, then proceeds directly to the next virtual device. The
second command checks cancellation during startup and at the first USB
read. Run both on an idle Mac with no other controllers connected.

```sh
export SDK_TEST_MACUSBIP="$app/Contents/Helpers/USBIP Client.app"
bash test-profiles.sh --sdl-hotplug "$SDK_TEST_MACUSBIP"
cargo test --locked --manifest-path ../../../Cargo.toml -p vibeshine-input-devices \
    --test usbip cancel_mac_gamepads_while_enumerating -- --ignored --exact
```
