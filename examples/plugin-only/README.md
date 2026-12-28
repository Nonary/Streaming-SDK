# Add plugins to an existing viewer

[viewer.c](viewer.c) owns the frame loop. It uses the public
[`plugin_manager.h`](../../client/include/plugin_manager.h) and links
`streaming_plugins`. The app keeps its transport, decoder, clock and frame sink.
The SDK discovers providers, validates settings, resolves saved choices, loads
the selected libraries, runs the filter chain and closes each provider.

## Try it

From the SDK root, with Cargo, the SDK's OpenSSL build prerequisites, a C11
compiler, Python 3.9+ and FFmpeg with `-fps_mode` support, run

```sh
cargo build --manifest-path plugins/Cargo.toml --locked -p streaming-plugins-c
python3 examples/plugin-only/check.py --library plugins/target/debug/libstreaming_plugins.so
```

Pass the actual library path if using a custom Cargo target directory. Use
`libstreaming_plugins.dylib` on macOS or `streaming_plugins.dll` with MinGW GCC
and the Windows GNU Rust toolchain. Set `CC` to select a compiler. To try this
from another project, copy just this example directory and pass
`--sdk /absolute/path/to/Streaming-SDK` to the copied `check.py`.

The test streams a bundled H.264 clip over loopback TCP to FFmpeg, pipes decoded
I420 frames through the C viewer and checks every output byte. `--offline` uses
pipes for the entire test. Neither mode needs a server, an account, an existing
profile or an external connection. The test builds the SDK's Levels provider
unchanged and uses its real settings manifest. It also checks a signed data-only
filter from the offline collection, saved settings, competing providers,
incompatible ABI rejection and cleanup on truncated input. [contracts.c](contracts.c)
checks preflight, renderer metadata opt-in and recovery on the first fresh frame
after a failing filter. Settings changes leave an open stream unchanged.

Build with `--workspace` in place of `-p streaming-plugins-c` and pass
`--helper plugins/target/debug/streaming-plugin-manager` to also check
edits from a separate [Python launcher](../../client/examples/providers/settings.py).
See the [management guide](../../plugins/README.md) for the other contracts.

## Integration points

1. Create a manager per app with an ID, semantic version and two separate
   absolute directories. Use a private writable location for settings and a
   trusted package directory for native libraries and bindings. Native code
   runs with the privileges of your app.
2. Use `m7_plugins_request` for management. The sample passes its remaining
   command-line arguments through and prints the returned JSON. A UI can use
   `state` to populate settings and choices, `save-settings` with the returned
   revision to save changes, and `choose` to resolve conflicts. Release each
   reply with `m7_plugins_free`. Keep these operations off the render thread.
3. Open `video-filter/1` once with the stream parameters. After each decode,
   call `m7_plugins_filter` on the writable packed frame. Empty selections
   pass through. Discard the frame on error. Close the session at stream end.
   Open a new session to adopt changes. Destroy the manager when done.

The minimal Linux build of the viewer itself is

```sh
cc -std=c11 -Iclient/include examples/plugin-only/viewer.c \
  -Lplugins/target/debug -Wl,-rpath,"$PWD/plugins/target/debug" -lstreaming_plugins -o viewer
```

`viewer PRIVATE_DATA TRUSTED_PACKAGE state` prints the catalog. With only the
two paths it reads 1280×720 I420 frames on stdin and writes them to stdout.
The CLI is a demonstration of an in-process API. An application can call these
same functions directly.

## Keep a filter inside the viewer

Build the same viewer with `-DWITH_OWNER`. Its
[adapter](owner.h) takes the existing `brighten` function and registers it
as `core.video-filter.viewer`. The application passes its per-stream
`Viewer` object to `m7_plugins_open_for`. The usual SDK settings page
controls gain and the enable switch. The decoder and frame sink stay the same.

`check.py` builds both variants. It loads an ordinary
[decorator](decorator.c) declaring `"supports": {"core.video-filter.viewer": "^1"}`,
checks that it calls the viewer exactly once, and then adds a competing Levels
provider. Choosing Levels skips both the viewer filter and its decorator.
Choosing the viewer restores the stack. Tests also cover incompatible version
ranges, edits during streaming, cleanup order, and a failing decorator.
The viewer discards the failed frame and resumes on the next one when the
SDK has selected a fallback.

## Optional pacing

[owner_pacing.c](owner_pacing.c) registers a policy already linked into a
64-bit presenter. It owns its clock and supplies the normal `M7PacingV1`
table. After building the plugin manager, run

```sh
python3 -B examples/plugin-only/check_pacing.py --library plugins/target/debug/libstreaming_plugins.so
```

Substitute the library path for your platform. This test needs only the
C compiler, Python and the SDK plugin manager. It checks the original
deadline, the SDK's unchanged Cushion code with a compatible binding,
independent settings, a selected replacement and restoration of the decorated
policy. It also checks that malformed tables and refused settings release the
stack. For an Android ARM64 build, set `CC` to the NDK compiler and pass
`--android-runner` with the path to the guest runner.

[pacing.c](pacing.c) drives a policy from the application's own clock and
compares deadlines with and without the SDK's Cushion wrapper. In the full
SDK checkout on Linux, run
`bash scripts/test-pacing-adapter.sh plugins/target/debug/libstreaming_plugins.so`
after building the C library.

## Optional rendering

Add `--draw gl`, `--draw gl21` or `--draw gles` on Linux, `--draw gl21` on
macOS, or `--draw d3d11` on Windows. The SDL examples require SDL 3 development
files, pkg-config and the chosen OpenGL or OpenGL ES backend. Linux uses the
offscreen SDL driver with software rendering. Windows uses a D3D11 WARP device.

[draw.c](draw.c) and [draw_win.c](draw_win.c) use the public
[`plugin_draw.h`](../../client/include/plugin_draw.h) adapter after the app
renders each picture. The app owns its device and presentation. The tests
read back 60 pictures to check that the SDK's Warm example halves only blue.
The builds include `modules/client/plugin_draw.c` and, for SDL, `draw_gl.c`.

For an Android ARM64 cross-check, set `CC` to the NDK clang target driver, pass
the Android build of `libstreaming_plugins.so`, and add
`--android-runner /path/to/runner`. The runner must invoke the guest binary
with its remaining arguments and standard streams intact, expose the host's
temporary directory at the same path, and add `ANDROID_GUEST_LIBS` to the
guest library search path. This checks the CPU integration only.

## Keep the viewer's viewport

Use `m7_draw_open_for` to lend a live view object to your linked draw
and source providers. The [viewer crop adapter](owner_view.h) reads the
app's existing state. Its `M7OwnerOpenV1` request carries the selected GPU
device and backend too. The `--draw` checks compare the crop plus a packaged
effect against the same picture produced by the packaged Zoom provider.
