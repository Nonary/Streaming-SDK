# Optional streaming modules

Each implementation is a separate dependency or native build. The host and plugin interface crates keep these dependencies optional. The [client runtime](../runtime/README.md) includes its input, decode, redirection and update libraries. Applications pin the SDK for reproducible builds. An installed application can also select a newer, operator-approved artifact on its next launch. The submodule pointer stays fixed.

## Use in a fork

Select just the crates you use. This example assumes an SDK checkout at `sdk/` beside your Cargo manifest.

```toml
[dependencies]
streaming-input = { path = "sdk/modules/input", features = ["updates"] }
streaming-updates = { path = "sdk/modules/updates" }
streaming-decode = { path = "sdk/modules/decode" }
vibeshine-encode = { path = "sdk/modules/host/encode", features = ["pyrowave"] }
vibeshine-display-engine = { path = "sdk/modules/host/display-engine", features = ["capture"] }
streaming-redirection = { path = "sdk/modules/redirection", features = ["client"] }
```

For a client, call `streaming_input::vk(scancode)`. For a host, iterate `streaming_input::KEYS`. Leave off the input crate's `updates` feature for a dependency-free built-in map. The [input-map example](input/examples/input-map.rs) is a standalone consumer including its update commands. Call `streaming_updates::command` only with an app-approved module descriptor. A custom module specifies its own ID, contract, target, bundled version, size limit and validator. Read the verified bytes or file path with `streaming_updates::selected` when creating the provider. Keep that provider alive for the entire session.

### Gamepad and USB/IP integration

The [USB/IP guide](usbip/README.md) covers SDL conversion, gamepad emulation,
the signed MacUSBIP receiver and independent import and export over app-owned
streams. Both hosts and clients can depend on `streaming-usbip` separately.
Emulation keeps USB traffic local to the host. Forwarding carries the selected device over an authenticated stream.

## Release units

The table describes the modular Linux distribution. Each ID has one signing pin, version and rollback history. Providers can remain separate source crates. Run `modules list` on the installed executable for its exact ID, signing contract, target and bundled version.

| Release | Contents |
| --- | --- |
| `host.encode` | FFmpeg, platform encoders, PyroWave and HDR conversion. The Windows implementation includes NVIDIA TrueHDR and Windows Auto HDR. |
| `host.input` | Keyboard mapping, packet decoding, controllers, DualSense and Linux uinput |
| `host.display` | Display management and virtual-screen capture |
| `host.redirection` | Desktop clipboard service with existing read and write grants |
| `host.audio`, `host.apollo`, `host.remote-sessions`, `host.steam` | Independent host providers |
| `client.decode` | FFmpeg and, when enabled, PyroWave decoding and Vulkan device ownership |
| `client.render` | SDL HUD, OpenGL drawing and PyroWave Vulkan presentation when enabled. A regular build accepts an SDL or DXGI render provider. |
| `client.input` | One package containing a keyboard map, desktop provider and SDL or Windows controller providers |
| `client.audio` | One `audio-output/1` provider for both local Opus and stereo workers |
| `client.redirection` | Clipboard paste limits. Both sides retain their existing authorization checks. See the separate [USB/IP bridge](usbip/README.md#forward-an-existing-usbip-export) for physical devices. |
| `client.vrr`, `client.frame-repair`, `client.transport` | VRR, frame repair and Common-C with ENet, each independently replaceable |

### Migration

Build the new package once. Replace previous pins for `host.encoder`, `host.pyrowave`, `host.truehdr` and the standalone FFmpeg bridge with a matching `host.encode` distribution feed. Replace `host.virtual-screen` and `host.display-engine` with `host.display`. Move clipboard, Steam and Apollo to `host.redirection`, `host.steam` and `host.apollo`. The transport update ID is now `client.transport`. Re-sign compatible VRR and repair payloads as `client.vrr` and `client.frame-repair`. Keep installed provider IDs, filenames, settings and grants unchanged. A renamed signed manifest needs a new signature.

A data-only key for the old keyboard maps cannot authorize executable input updates. Replace the pin with a trusted native publisher and set `"native": true` on the input entry. The modular host needs this for `host.input`. The client still accepts a map-only source without that flag. Remove superseded per-provider pins after migration. A packaged custom binding retains its own identity. Legacy Tsuki commands remain available for existing bindings.

### Client provider updates

Run your packaged client with `modules list`, for example `moonlight-7 modules list` in Tsuki. Each row gives the ID, contract, target and bundled version to use with `publish.py`. Every [provider slot](https://github.com/Nonary/Tsuki/blob/main/docs/core-plugins.md) supports versioned package bindings. This includes launcher resources, protocol data, session hooks, host and session providers, pacing, decode, rendering, filters, repair, video sources, drawing, controllers, desktop input, audio and data output. A binding that shares a library follows the library owner's update. A binding without a valid version needs a package revision first.

For a linked default in a regular build, publish a [native provider](../client/include) implementing the listed C contract and exact ID. The original implementation stays in the executable for fallback. Install both GameStream host and session replacements before first activation. Thereafter update either independently while preserving their shared protocol. Use a Qt RCC for the launcher and JSON for client protocol data. Keep the existing settings schema and permissions. Use `plugins check-media` to verify the installed native tables.

### Linux modular packages

Ordinary Cargo builds keep their load-time libraries linked. Their individual FFmpeg bridge and map contracts continue to work. A Linux distribution adds the combined host and client libraries listed above. Install CMake, Python 3, SDL2, OpenGL, FreeType, a C++ compiler and the normal codec dependencies. Linux PyroWave builds use the [bundled codec sources](../runtime/vendor/README.md) and the [native toolchain](../runtime/README.md). Build a precompiled archive with `STREAMING_SHARED=1` for modular linking, or let the client build it from source. Set `M7_PYRO_LIB_DIR` to an empty string for a standard-only package.

Start with a recursive app checkout, the app's usual native build dependencies and pinned sources, Rust, binutils, glibc and patchelf. From the app root, fetch dependencies once, then choose the matching build command. The output directory must be new. Package the whole directory alongside the app's ordinary assets and core plugins.

```sh
cargo fetch --locked
cargo fetch --locked --manifest-path sdk/modules/Cargo.toml
# Amaterasu
python3 -B sdk/modules/distribution.py build host . out/host --target-dir target/modular
out/host/vibeshine-core modules list
# Tsuki
python3 -B sdk/modules/distribution.py build client . out/client --target-dir target/modular
out/client/moonlight-7 modules list
```

For your own client, use the [runtime](../runtime/README.md) as the only SDK dependency. The distribution builder exports callbacks on the final executable and installs the SDK's VRR and frame repair modules. It selects the default Cargo workspace binary and keeps its name. Use `--package media-shell --bin example-viewer` to select a particular target. For a manual modular build outside the builder, include [link.rs](../runtime/link.rs) from your executable's build script.

Try the standalone player from the SDK root on Linux. These commands build and test its own distribution, including signed replacement and rollback of transport, decoding and rendering.

```sh
cargo fetch --locked --manifest-path examples/client/Cargo.toml
cargo fetch --locked --manifest-path modules/Cargo.toml
python3 -B modules/distribution.py build client examples/client out/player --target-dir target/modular
out/player/standalone-client modules list
python3 -B modules/test-distribution.py out/player
```

The tests exercise the SDK backend CLI. An embedded player can forward CLI commands to `Client::main` as in the example. If you package extra executables alongside the launcher, pass `--bin` with its filename to `test-distribution.py`.

Use one trusted private installation per service account and update configuration. Start the named executable, which verifies local selections, restores bundled libraries if needed and replaces changed files in `active/` by atomic rename before starting `streaming-runtime`. The account needs write access to `active/` when switching. Keep the bootstrap, runtime, bundled files and `components.json` together. Rollback commands for these libraries work even when the runtime cannot start.

To ship a fix, keep the original package as the baseline, build the edited source with identical dependencies, profile, target and toolchain into a separate directory, and sign only the changed library. For example, from Amaterasu with the new build in `out/candidate` run

```sh
python3 -B sdk/modules/distribution.py publish out/host out/input-feed /private/input.pem \
  out/candidate/bundled/libvibeshine_input_devices.so host.input 0.1.1
python3 -B sdk/modules/test-distribution.py out/host
```

Use a distinct feed per module, target and baseline contract. Only pass trusted build outputs to the publisher. It checks the filename, original digest, Rust compiler identity for host libraries and dynamic symbol resolution against the original runtime and peers with `ldd -r`. The signed contract fingerprints the distribution. **Rust has no stable native ABI.** These checks cannot prove layout, ownership, inlining or behavior compatibility. Limit releases to compatible implementation changes, test with the original package and supported combinations of peer updates, and ship a fresh application for incompatible changes. Independently built forks need their own native builds and signing feeds. C contracts and data modules can share a feed across compatible builds.

## Install a single update

Use a private directory controlled by the application or service account. Set `STREAMING_MODULES` to the absolute path of a JSON file there, in both the updater and the app environment. Each entry pins one source and the **32 raw bytes of its Ed25519 public key in hex**. Obtain the key independently from a trusted distributor. A native publisher can run code with all application privileges. Never accept keys or source configuration from a community feed. Without a configured source the app uses its bundled defaults and makes no module requests.

```json
{
  "client.input": {
    "native": true,
    "repository": "https://updates.example.org/client.input",
    "key": "<64 hex digits>"
  },
  "host.encode": {
    "repository": "https://updates.example.org/host.encode/x86_64-unknown-linux-gnu",
    "key": "<64 hex digits>"
  }
}
```

An absolute local repository path also works. Each repository serves `latest.json` and a blob named by its SHA-256 digest. Use a direct HTTPS endpoint without redirects. Each check reads just the signed offer. An update fetches one payload, verifies it and atomically changes that module's selection in the adjacent `modules.installed` directory. Keep this directory private and separate from the repository.

```sh
export STREAMING_MODULES=/absolute/private/path/modules.json
moonlight-7 modules check client.input
moonlight-7 modules update client.input
moonlight-7 modules status client.input
moonlight-7 modules rollback client.input
vibeshine-core modules update host.encode
```

Status shows the selected version for the next launch. Restart the host or start a new viewer process when convenient. Running sessions are never restarted by these commands. Verification repeats before use. Invalid local data falls back to bundled defaults. An unverifiable client redirection policy disables paste for that process. Rollback selects the previous verified version, then the bundled one. Network updates cannot reinstall a rolled-back release. Publish a higher version to roll forward. If native initialization fails, roll back before retrying. Keep old artifacts until no process uses them.

## Publish one module

Run from this directory. For private distribution libraries use `distribution.py publish` above. The **Build a module** workflow builds unsigned input, VRR, repair and standalone bridge artifacts. For the shared audio output use a native `core.opus-sdl` provider with the `audio-output/1` table. The client sends decoded PCM to the output selected by either worker.

For input, use `pack-input.py` with any combination of `--keys`, `--desktop` (`core.sdl-desktop`), `--controller` (`core.sdl-gamepad`) and Windows `--xinput` (`core.xinput`). Each release is a complete selection. Missing parts use the built-in implementation. Sign the result as `client.input` with the `client-input/1` contract and the target triple. For a data-only client redirection policy use `{"clipboard_max_bytes":65535}`, contract `redirection/1` and target `any`. Zero disables paste.

```sh
cargo run --locked -p streaming-input --features updates --example input-map -- export client.input > client.input.json
python3 pack-input.py client.input.bin --keys client.input.json
# Separate bridge builds for ordinary clients and hosts
bash build-codecs.sh host.encode out
bash build-codecs.sh client.decode out
cmake -S client/core-vrr -B out/core-vrr -DCMAKE_BUILD_TYPE=Release
cmake --build out/core-vrr
cmake -S client/core-repair -B out/core-repair -DCMAKE_BUILD_TYPE=Release
cmake --build out/core-repair
```

Use the target distribution's FFmpeg, GPU and SDL development libraries. Keep the release signing key outside the repository and release directory. Use a stable semantic version strictly higher than both the bundled version and the last release for that module. Pass `any` for input data and the application's Rust target triple for a native module.

```sh
python3 publish.py out/feed/client.input /private/input.pem client.input.bin client.input client-input/1 x86_64-unknown-linux-gnu 0.1.1
python3 publish.py out/feed/client.vrr /private/vrr.pem out/core-vrr/core.vrr.so client.vrr video-pacing/1 x86_64-unknown-linux-gnu 2.0.0
```

Publish the digest file before replacing `latest.json`. The signing tool uses OpenSSL Ed25519. The verifier checks the exact signed manifest, ID, contract, platform, size, stable version and digest before activation. A new ABI or new permissions require an app release.

## Verify

```sh
cargo test --workspace --all-features --locked
cargo build --locked -p streaming-input --features updates --example input-map
python3 -B test-input.py target/debug/examples/input-map
python3 -B smoke.py /path/to/moonlight-7 /path/to/vibeshine-core ../runtime/assets/sweep-720p.h264au out
```

To test only the client, omit the host executable, for example `python3 -B smoke.py ../examples/client/target/debug/standalone-client ../runtime/assets/sweep-720p.h264au out`. Use an ordinary Cargo build for this test. Client-only checks use the decoder, pacing and repair artifacts. The combined command uses all four Linux artifacts built above, glibc loader diagnostics, temporary keys and a local repository. It checks actual library loads, H.264 encoding, video playback fixtures, rejection of invalid releases, rollback and unchanged executable hashes.
