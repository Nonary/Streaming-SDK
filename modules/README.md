# Optional streaming modules

Applications pin the SDK for reproducible builds. An installed application can select a newer, operator-approved artifact on its next launch while keeping the submodule pointer fixed.

## Use in a fork

Choose features on the [C API runtime](../abi/Cargo.toml). With the SDK
checked out at `sdk/`, add `"sdk"` to your app's Cargo workspace `exclude`
list so the SDK keeps its own workspaces. This command builds the viewer
modules without the SDL player.

```sh
cargo build --locked --manifest-path sdk/abi/Cargo.toml --no-default-features --features client-modules
```

- `client-modules` provides the [decoder, HUD and launcher input](../abi/players.md).
- `host-modules` provides the [built-in host providers](host/README.md).
- Each role enables its own [keyboard map](../abi/keymap.md) and grants. Both use the same [SDL controller conversions](input/README.md) and [USB/IP](usbip/README.md).
- For the [complete player](../examples/client/README.md), enable `client`. Add `client-managers` or `host-managers` for the corresponding [plugin manager](../abi/managers.md).

In C, include [streaming_sdk.h](../abi/include/streaming_sdk.h) and
[streaming_catalog.h](../abi/include/streaming_catalog.h), then link
`streaming_abi`. Open `STREAMING_DOMAIN_KEYMAP` with `streaming_open_v1`,
call `STREAMING_METHOD_KEYMAP_VK` with the JSON number `4` using
`streaming_call_v1`, and close with `streaming_close_v1` on the same thread.
Copy the writer's result before returning. The active map returns a virtual
key or JSON `null` for an unmapped scancode.

The [Rust binding](../abi/bindings/rust/README.md) calls the same C symbols.
Set `STREAMING_ABI_LIB_DIR` to the directory containing the shared library
when building your app and make that library available to the runtime loader.

```toml
[dependencies]
streaming-sdk = { path = "sdk/abi/bindings/rust" }
```

```rust
use streaming_sdk::{Endpoint, Result, catalog};

fn main() -> Result<()> {
    let mut map = Endpoint::open(catalog::DOMAIN_KEYMAP, b"{}")?;
    let key: Option<u8> = map.call_json(catalog::METHOD_KEYMAP_VK, &4u32)?;
    println!("{key:?}");
    map.close()
}
```

Use `keys` with empty input for the active host map. Configure
[trusted update sources](../abi/updates.md) before the first lookup.
Give the updater only application-approved descriptors or grants. Keep
the selected provider alive for the session.

Provider developers can still build individual crates. For example,
the input crate has a dependency-free built-in map with `updates` disabled.
The [input-map tool](input/examples/input-map.rs) enables update commands.

### Gamepad and USB/IP integration

The [USB/IP guide](usbip/README.md) covers SDL conversion, gamepad emulation,
the signed MacUSBIP receiver and independent import and export over app-owned
streams. Open [`usbip`](../abi/usbip.md) with a trusted peer per session.
Emulation keeps USB traffic local to the host. Forwarding carries the selected device over an authenticated stream.

## Release units

### Independently selected providers and resources

Use the application's `modules list` for the exact version, target and contract.
These updates use the signed store in ordinary builds as well as in modular
distributions. Each ID gets a separate publisher pin, feed and rollback history.
Only enable native code and UI publishers trusted to run with the application's
privileges. Keep the configuration and installation directory private to the
account running the application.

| ID | Changes independently | When it takes effect |
| --- | --- | --- |
| [`client.input.policy`](client/input/README.md) | Playback shortcuts, mouse emulation and feedback policy | Next player process |
| [`client.launcher.input`](../client/qt/README.md) | Qt navigation, controller mapping and polling | Next launcher start |
| `client.launcher.ui` | Versioned Qt resource, including the application's UI defaults | Next launcher start |
| [`client.video.hud`](hud/README.md) | Statistics layout and live text on built-in renderers | Next renderer open |
| [`host.management.console`](web-console/README.md) | Complete web console | Next management listener start on linked hosts. A signed host swaps its verified console and pairing policy live. |
| `host.input.devices` | Keyboard map on a signed host | When all sessions have ended |
| [`host.input.pointer`](device-output/POINTER.md) | Touch, pen and absolute pointer conversion on Linux and Windows | Next pointer helper |
| [`host.input.desktop`](device-output/DESKTOP.md) | Windows keyboard and mouse device output | Next shared desktop route |
| `host.input.controller` | Windows virtual gamepad device interface | Next device open |
| `host.video.capture` | Windows x64 capture backend built in the Amaterasu workspace | Next capture |
| `host.session.seats` | [Linux private desktop worker](../host-runtime/crates/linux-seat/README.md) or [Windows managed seat helpers](seat-helpers/README.md) | Next private desktop on Linux, when all sessions have ended on Windows |

Build the device providers from this directory with
`cargo build --locked --release -p streaming-host-device-output --example pointer_output`.
On Windows use `--example desktop_input` and `--example vhf_port` for the two
other providers. Use the actual target reported by the host when signing.
For the Windows seat package, follow its machine configuration rules.

The host retains device ownership, grants, session cleanup and recovery.
A selected release can still fail its runtime interface checks. Check the
provider's observable behavior on the next start and use `modules rollback ID`
to revert the selection. Changing one provider does not migrate the others.

### Modular Linux distribution

The table describes the modular Linux distribution. Each ID has one signing pin, version and rollback history. Providers can remain separate source crates. Run `modules list` on the installed executable for its exact ID, signing contract, target and bundled version.

| Release | Contents |
| --- | --- |
| `host.video.encoder` | FFmpeg, platform encoders, PyroWave and HDR conversion. The Windows implementation includes NVIDIA TrueHDR and Windows Auto HDR. |
| `host.input.devices` | Keyboard mapping, packet decoding, controllers, DualSense and Linux uinput |
| `host.video.display` | Display management and virtual-screen capture |
| `host.device.redirection` | Desktop clipboard service with existing read and write grants |
| `host.audio.capture`, `host.protocol.apollo`, `host.session.remote`, `host.library.steam` | Independent host providers |
| `client.video.decoder` | FFmpeg and, when enabled, PyroWave decoding and Vulkan device ownership |
| `client.video.renderer` | SDL HUD, OpenGL drawing and PyroWave Vulkan presentation when enabled. A regular build accepts an SDL or DXGI render provider. |
| `client.input.devices` | One package containing a keyboard map, desktop provider and SDL or Windows controller providers |
| `client.audio.output` | One `audio-output/1` provider for both local Opus and stereo workers |
| `client.device.redirection` | Clipboard paste limits. Both sides retain their existing authorization checks. See the separate [USB/IP bridge](usbip/README.md#forward-an-existing-usbip-export) for physical devices. |
| `client.video.pacing`, `client.video.repair`, `client.network.transport` | VRR, frame repair and Common-C with ENet, each independently replaceable |

### Migration

Build the new package once. Replace previous pins for `host.encoder`, `host.pyrowave`, `host.truehdr` and the standalone FFmpeg bridge with a matching `host.video.encoder` distribution feed. Replace `host.virtual-screen` and `host.display-engine` with `host.video.display`. Move clipboard, Steam and Apollo to `host.device.redirection`, `host.library.steam` and `host.protocol.apollo`. The transport update ID is now `client.network.transport`. Re-sign compatible VRR and repair payloads as `client.video.pacing` and `client.video.repair`. Keep installed provider IDs, filenames, settings and grants unchanged. A renamed signed manifest needs a new signature.

A data-only key for the old keyboard maps cannot authorize executable input updates. Replace the pin with a trusted native publisher and set `"native": true` on the input entry. The modular host needs this for `host.input.devices`. The client still accepts a map-only source without that flag. Remove superseded per-provider pins after migration. A packaged custom binding retains its own identity. Legacy Tsuki commands remain available for existing bindings.

### Client provider updates

Run your packaged client with `modules list`, for example `tsuki modules list` in Tsuki. Each row gives the ID, contract, target and bundled version to use with `publish.py`. Every [provider slot](https://github.com/Nonary/Tsuki/blob/main/docs/core-plugins.md) supports versioned package bindings. This includes launcher resources, protocol data, session hooks, host and session providers, pacing, decode, rendering, filters, repair, video sources, drawing, controllers, desktop input, audio and data output. A binding that shares a library follows the library owner's update. A binding without a valid version needs a package revision first.

For a linked default in a regular build, publish a [native provider](../client/include) implementing the listed C contract and exact ID. The original implementation stays in the executable for fallback. Install both GameStream host and session replacements before first activation. Thereafter update either independently while preserving their shared protocol. Use a Qt RCC for the launcher and JSON for client protocol data. Keep the existing settings schema and permissions. On Linux and Windows, [stock policies](../runtime/README.md) use an isolated worker by default. Updates marked `requires_native_mode` stay staged while isolation is active. Run `plugins check-media` in each mode to verify the embedded policies and the trusted native tables separately.

### Sandboxed client updates

On Linux and Windows, `client.worker.*` modules use `client-worker/3`. Each signed image has one role, platform and version. Workers run with the same restrictions as the embedded fallback. They cover launcher layout and controller navigation, input policy and devices, host and session negotiation, transport selection, decoder and renderer policy, audio, filters, HUD, pacing, repair and optional multiseat. Run `tsuki plugins check-workers` to exercise each available role and see the version that actually answered. A failed first open uses the bundled worker. An active session keeps its selection until teardown.

Use `client.launcher.ui` for a full Qt scene. The sandboxed launcher passes verified resources to the isolated display worker. The trusted window retains pairing, settings and recovery. Press F10 outside a stream to return to the built-in scene. The scheduler lists the providers eligible for the current mode on the stock channel. Custom feeds can stage both variants. Use `feed.py` to generate pins, including `"native": true` for executable worker images.

The app still owns the sandbox, permissions, wire formats and device access. Changing those requires a baseline release. To replace the native transport, codec and rendering libraries themselves, use the Linux modular package and its distribution-specific feeds below.

From a Linux Tsuki checkout with the backend and Qt launcher built, test with a fresh output directory and a disposable signing key generated by the test.

```sh
python3 -B sdk/modules/release/build.py client out/modules
python3 -B scripts/test-worker-updates.py target/debug/tsuki out/modules --qt out/qt
```

### Linux modular packages

Ordinary Cargo builds keep their load-time libraries linked. Their individual FFmpeg bridge and map contracts continue to work. A Linux distribution adds the combined host and client libraries listed above. Its bootstrap selects signed `distribution/2` transport, decode and render libraries before the client starts. Those libraries form part of the trusted runtime in both modes.

Install CMake, Python 3, SDL2, OpenGL, FreeType, a C++ compiler and the normal codec dependencies. Linux PyroWave builds use the [bundled codec sources](../runtime/vendor/README.md) and the [native toolchain](../runtime/README.md). Build a precompiled archive with `STREAMING_SHARED=1` for modular linking, or let the client build it from source. Set `STREAMING_PYRO_LIB_DIR` to an empty string for a standard-only package.

Start with a recursive app checkout, the app's usual native build dependencies and pinned sources, Rust, binutils, glibc and patchelf. From the app root, fetch dependencies once, then choose the matching build command. The output directory must be new. Package the whole directory alongside the app's ordinary assets and core plugins.

```sh
cargo fetch --locked
cargo fetch --locked --manifest-path sdk/modules/Cargo.toml
# Amaterasu
python3 -B sdk/modules/distribution.py build host . out/host --target-dir target/modular
out/host/vibeshine-core modules list
# Tsuki builds the embedded worker offline.
cargo fetch --locked --manifest-path sdk/runtime/Cargo.toml
python3 -B sdk/modules/distribution.py build client . out/client --target-dir target/modular
out/client/tsuki modules list
```

For Amaterasu the builder stages the Rust binding, ABI sources, contracts
and stream compatibility library in a temporary workspace. It builds the
ABI as an `rlib` there so the host embeds the C entry points and shares
the replaceable providers. The distribution includes its Cargo-pinned
AWS-LC shared library. Keep this image beside `streaming-runtime` so the
runtime and SDK use one provider instance for authentication.
The SDK checkout keeps its normal library outputs.
Run `python3 -B sdk/modules/test-distribution.py out/host` to verify the
inventory, signed replacements and rollback in a disposable copy.

For applications with `plugins peers-v1`, add `--peer-worker` to either build
command to include [the native peer adapter](../groups/adapter/README.md).
Fetch its lockfile dependencies first with
`cargo fetch --locked --manifest-path sdk/groups/adapter/Cargo.toml`.
The builder installs a separate executable at `libexec/streaming-peer-worker`.
The operator still reviews and pins the installed adapter path and SHA-256
alongside the selected libraries. Module updates leave the adapter unchanged.
To test the installed adapter, run
`python3 -B sdk/modules/test-distribution.py out/client --peer-worker tsuki`
or `python3 -B sdk/modules/test-distribution.py out/host --peer-worker amaterasu`.
Use the registered application ID for other clients. The fixture uses a C
compiler, Bubblewrap and an unprivileged account with user namespaces.

For your own Rust client, follow the [standalone player manifest](../examples/client/Cargo.toml).
Enable `embedded` on `streaming-sdk` and link `streaming-abi` with `client`
as the [player library](../examples/client/src/lib.rs) does.
The distribution builder exports callbacks on the final executable and installs the SDK's VRR and frame repair modules. It selects the default Cargo workspace binary and keeps its name. Use `--package media-shell --bin example-viewer` to select a particular target. For a manual modular build outside the builder, include [link.rs](../runtime/link.rs) from your executable's build script.

Try the standalone player from the SDK root on Linux. These commands build and test its own distribution, including signed replacement and rollback of transport, decoding and rendering.

```sh
cargo fetch --locked --manifest-path examples/client/Cargo.toml
cargo fetch --locked --manifest-path runtime/Cargo.toml
cargo fetch --locked --manifest-path modules/Cargo.toml
python3 -B modules/distribution.py build client examples/client out/player --target-dir target/modular
out/player/standalone-client modules list
python3 -B modules/test-distribution.py out/player
```

The tests exercise the SDK backend CLI. The [example](../examples/client/src/main.rs) forwards CLI commands to `main` on the [client endpoint](../abi/client.md). If you package extra executables alongside the launcher, pass `--bin` with its filename to `test-distribution.py`.

Use one trusted private installation per service account and update configuration. Start the named executable, which verifies local selections, restores bundled libraries if needed and replaces changed files in `active/` by atomic rename before starting `streaming-runtime`. The account needs write access to `active/` when switching. Keep the bootstrap, runtime, bundled files and `components.json` together. Rollback commands for these libraries work even when the runtime cannot start.

To ship a fix, keep the original package as the baseline, build the edited source with identical dependencies, profile, target and toolchain into a separate directory, and sign only the changed library. For example, from Amaterasu with the new build in `out/candidate` run

```sh
python3 -B sdk/modules/distribution.py publish out/host out/input-feed /private/input.pem \
  out/candidate/bundled/libstreaming_host_input_devices.so host.input.devices 0.1.1
python3 -B sdk/modules/test-distribution.py out/host
```

Use a distinct feed per module, target and baseline contract. Only pass trusted build outputs to the publisher. It checks the filename, original digest, Rust compiler identity for host libraries and dynamic symbol resolution against the original runtime and peers with `ldd -r`. The signed contract fingerprints the distribution. **Rust has no stable native ABI.** These checks cannot prove layout, ownership, inlining or behavior compatibility. Limit releases to compatible implementation changes, test with the original package and supported combinations of peer updates, and ship a fresh application for incompatible changes. Independently built forks need their own native builds and signing feeds. C contracts and data modules can share a feed across compatible builds.

## Core module self-updater

The [updates endpoint](../abi/updates.md) exposes the scheduler shared by Tsuki and Amaterasu through its `run` method.
Open **Settings → About → Core module updates** in Tsuki or
**Plugins → Core module updates** in the Amaterasu management console.
Only the local operator or distributor can provision a source. A browser
request, community plugin or release manifest cannot add a module or pin.

GitHub builds use **Stable** by default. The distributor can set `default_mode`
to `install` or `check` in its compiled `updates/channels.json`. This applies
only when there is no saved schedule. An explicit `off` survives restarts and
channel switches. Operator-provided sources and builds without this field
start with automatic updates off. In the report, `published: false` means the
verified catalog had no release for that module and target, not a failed check.

Change the channel in the UI or
with `tsuki modules updater channel pre-release` (on the host use
`vibeshine-core`). Choices are `stable` and `pre-release`.
Each channel keeps separate selections and rollback history. Components
switch when next opened. A custom `STREAMING_MODULES` file overrides
the built-in sources. See [publishing and promotion](release/README.md).

### Provision custom sources

Use an independently trusted Ed25519 **public** key and the exact packaged
application. From the SDK root, create a new configuration in an existing
private directory. Pass only the module IDs that this publisher may update.

```sh
python3 -B modules/feed.py /opt/client/streaming-client publisher.pub.pem \
  https://updates.example.org/core /private/client/modules.json client.device.redirection
python3 -B modules/feed.py /opt/host/streaming-host publisher.pub.pem \
  https://updates.example.org/core /private/host/modules.json host.management.console host.input.pointer --allow-code
```

The helper refuses to overwrite an existing file. Use `--allow-code` only
for publishers trusted to run code or supply UI with the application's
privileges. For multiple publishers, combine the approved entries in a
single operator-controlled file for that application. For the privileged
Windows seat helper, follow the [machine installation rules](seat-helpers/README.md).

The helper prints a feed per ID, target and contract. A contract with a
slash contributes multiple path segments, including the baseline fingerprint
for private libraries. An absolute local directory works for offline releases.
For example, publish a console release to the staging directory corresponding
to the URL printed for `host.management.console`, then serve that tree under the HTTPS base.

```sh
python3 -B modules/web-console/pack.py /build/host/web/dist console.web
python3 -B modules/publish.py /srv/core/host.management.console/any/web-console/1 \
  /private/signing/console.pem console.web host.management.console web-console/1 any 0.1.1
```

Keep signing keys outside the feed and client installations. Upload the
digest-named blob before replacing `latest.json`. Use `distribution.py publish`
for private libraries. Set `STREAMING_MODULES` to the absolute configuration
path in the launcher or service environment and in any maintenance shell.
The account needs write access to the adjacent installation store. Without
pins, the updater makes no release requests.

### Operate the updater

| Mode | Behavior while the launcher or host is running |
| --- | --- |
| `off` | Manual checks, updates and rollback only |
| `check` | Check for signed offers and show availability |
| `install` | Fetch and select eligible releases after verification |

Changing to an automatic mode makes the next timer tick due immediately.
The launcher and host check the schedule on startup and at one-minute
intervals while enabled. A full check or update schedules the next attempt
four hours later for GitHub channels or six hours later for custom feeds. Missed checks run on the next eligible tick. No standalone
daemon is required. The host keeps checking with the browser closed.

Both application CLIs expose the same JSON interface. Substitute
`vibeshine-core` and an appropriate host ID for Amaterasu.

```sh
tsuki modules updater status
tsuki modules updater policy check
tsuki modules updater tick
tsuki modules updater check
tsuki modules updater update client.video.hud
tsuki modules updater rollback client.video.hud
tsuki modules updater policy off
```

Omit the ID on `check` or `update` to operate on every configured module.
Rollback always requires one ID. Update checks each source again and selects
the latest compatible signed release. A failed module does not undo successful
updates to its peers. Check each entry's `error` even when the command succeeds.
A command-level error, such as an unknown ID, returns a nonzero exit code.
`last_check` and `next_check` are Unix seconds or null. `changed` describes
the current command. `selected` describes the next activation, which may
differ from what a running session uses.

The scheduler serializes writers per application and stores the mode, due time
and display cache alongside installed releases. Status verifies local artifacts.
An idle tick reads signed selection metadata without downloading or hashing each
installed library. The loader verifies the bytes again before use. Keep the
bundled files for recovery. Rollback preserves the highest accepted version,
so a rolled-back release needs a higher version to be selected again.

## Install a single update

Use a private directory controlled by the application or service account. Set `STREAMING_MODULES` to the absolute path of a JSON file there, in both the updater and the app environment. Each entry pins one source and the **32 raw bytes of its Ed25519 public key in hex**. Obtain the key independently from a trusted distributor. A native publisher can run code with all application privileges. Never accept keys or source configuration from a community feed. Without a configured source the app uses its bundled defaults and makes no module requests.

```json
{
  "client.input.devices": {
    "native": true,
    "repository": "https://updates.example.org/client.input.devices",
    "key": "<64 hex digits>"
  },
  "host.video.encoder": {
    "repository": "https://updates.example.org/host.video.encoder/x86_64-unknown-linux-gnu",
    "key": "<64 hex digits>"
  }
}
```

An absolute local repository path also works. Each repository serves `latest.json` and a blob named by its SHA-256 digest. Use a direct HTTPS endpoint without redirects. Each check reads just the signed offer. An update fetches one payload, verifies it and atomically changes that module's selection in the adjacent `modules.installed` directory. Keep this directory private and separate from the repository.

```sh
export STREAMING_MODULES=/absolute/private/path/modules.json
tsuki modules check client.input.devices
tsuki modules update client.input.devices
tsuki modules status client.input.devices
tsuki modules rollback client.input.devices
vibeshine-core modules update host.video.encoder
```

Status shows the selected version. Existing sessions keep their open providers. Managed hosts publish prepared changes at a safe boundary. A host that must replace process-wide code closes admission only after pending, active and paused sessions and their cleanup have finished. Linked applications decide how to relaunch. Start a new viewer process when convenient.

The host loader records a successfully initialized native interface for pointer, desktop, controller, Windows capture and independent FFmpeg updates. If verification or ABI loading fails, it tries the last successful signed build, then the bundled implementation. A busy device or unsupported stream does not trigger rollback. Verification repeats before use. Invalid local data falls back to bundled defaults. An unverifiable client redirection policy disables paste for that process. Rollback selects the previous verified version, then the bundled one. Network updates cannot reinstall a rolled-back release. Publish a higher version to roll forward. Keep old artifacts until no process uses them.

## Publish one module

Run from this directory. For private distribution libraries use `distribution.py publish` above. The **Build a module** workflow builds unsigned input, HUD, pointer, VRR, repair and standalone bridge artifacts. For the shared audio output use a native `core.opus-sdl` provider with the `audio-output/1` table. The client sends decoded PCM to the output selected by either worker.

For input, use `pack-input.py` with any combination of `--keys`, `--desktop` (`core.sdl-desktop`), `--controller` (`core.sdl-gamepad`) and Windows `--xinput` (`core.xinput`). Each release is a complete selection. Missing parts use the built-in implementation. Sign the result as `client.input.devices` with the `client-input/1` contract and the target triple. For a data-only client redirection policy use `{"clipboard_max_bytes":65535}`, contract `redirection/1` and target `any`. Zero disables paste.

```sh
cargo run --locked -p streaming-input --example input-map -- export client.input.devices > client.input.devices.json
python3 pack-input.py client.input.devices.bin --keys client.input.devices.json
# Separate bridge builds for ordinary clients and hosts
bash build-codecs.sh host.video.encoder out
bash build-codecs.sh client.video.decoder out
cmake -S client/core-vrr -B out/core-vrr -DCMAKE_BUILD_TYPE=Release
cmake --build out/core-vrr
cmake -S client/core-repair -B out/core-repair -DCMAKE_BUILD_TYPE=Release
cmake --build out/core-repair
```

Use the target distribution's FFmpeg, GPU and SDL development libraries. Keep the release signing key outside the repository and release directory. Use a stable semantic version strictly higher than both the bundled version and the last release for that module. Pass `any` for input data and the application's Rust target triple for a native module.

```sh
python3 publish.py out/feed/client.input.devices /private/input.pem client.input.devices.bin client.input.devices client-input/1 x86_64-unknown-linux-gnu 0.1.1
python3 publish.py out/feed/client.video.pacing /private/vrr.pem out/core-vrr/core.vrr.so client.video.pacing video-pacing/1 x86_64-unknown-linux-gnu 2.0.0
```

Publish the digest file before replacing `latest.json`. The signing tool uses OpenSSL Ed25519. The verifier checks the exact signed manifest, ID, contract, platform, size, stable version and digest before activation. A new ABI or new permissions require an app release.

## Verify

```sh
cargo test --workspace --all-features --locked
cargo build --locked -p streaming-input --example input-map
python3 -B test-input.py target/debug/examples/input-map
python3 -B smoke.py /path/to/streaming-client /path/to/streaming-host ../runtime/assets/sweep-720p.h264au out
```

To test only the client, omit the host executable, for example `python3 -B smoke.py ../examples/client/target/debug/standalone-client ../runtime/assets/sweep-720p.h264au out`. Use an ordinary Cargo build for this test. Client-only checks use the decoder, pacing and repair artifacts. The combined command uses all four Linux artifacts built above, glibc loader diagnostics, temporary keys and a local repository. It checks actual library loads, H.264 encoding, video playback fixtures, rejection of invalid releases, rollback and unchanged executable hashes.
