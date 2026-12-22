# Optional streaming modules

Each implementation is a separate dependency or native build. The base host and client SDKs pull in none of these modules. Applications pin the SDK for reproducible builds. An installed application can also select a newer, operator-approved artifact on its next launch. The submodule pointer stays fixed.

## Use in a fork

Select just the crates you use. This example assumes an SDK checkout at `sdk/` beside your Cargo manifest.

```toml
[dependencies]
streaming-input = { path = "sdk/modules/input", features = ["updates"] }
streaming-updates = { path = "sdk/modules/updates" }
streaming-decode = { path = "sdk/modules/decode" }
vibeshine-encode = { path = "sdk/modules/host/encode", features = ["updates"] }
```

For a client, call `streaming_input::vk(scancode)`. For a host, iterate `streaming_input::KEYS`. Leave off the input crate's `updates` feature for a dependency-free built-in map. The [input-map example](input/examples/input-map.rs) is a standalone consumer including its update commands. Call `streaming_updates::command` only with an app-approved module descriptor. A custom module specifies its own ID, contract, target, bundled version, size limit and validator. Read the verified bytes or file path with `streaming_updates::selected` when creating the provider. Keep that provider alive for the entire session.

### Independently downloadable artifacts

| App | Module ID | Contract | Update boundary |
| --- | --- | --- | --- |
| Tsuki | `client.input` | `sdl-vk/1` | Complete JSON table of SDL scancode and virtual key pairs |
| Amaterasu | `host.input` | `vk-hid-evdev/1` | Complete JSON table of virtual key, HID usage and evdev code triples |
| Tsuki | `client.decode` | `ml-ffmpeg/1` | Linux FFmpeg decoder, including VA-API |
| Amaterasu | `host.encode` | `vibe-ffmpeg/1` | Linux FFmpeg C bridge, including compatible GPU operations |
| Tsuki | `core.vrr` | `video-pacing/1` | Bundled Linux or Windows pacing library |
| Tsuki | `core.video-repair.fsr3` | `video-repair/1` | Bundled Linux or Windows repair library |

The two keyboard maps can ship separately. Input device ownership, controller drivers and event routing remain in the apps. The FFmpeg artifacts implement the C entry points used by the Rust adapters. Keep the ABI, struct layouts, build capabilities and system libraries compatible. The host checks the complete set of required encoder symbols before opening handles. The client passes its own clock to the decoder. PyroWave and direct GPU paths outside these bridges stay linked. Pacing and repair updates reuse the original package's binding and settings schema.

[Additional host crates](host) include audio, clipboard, display management, virtual screens, Steam library, TrueHDR, PyroWave, Apollo compatibility and remote sessions. Add their paths individually. Apollo and remote sessions can also ship through Amaterasu's existing [signed Linux worker updater](https://github.com/Nonary/Amaterasu/blob/main/docs/package-updates.md) using their `worker` features. Linked Rust implementations outside the table still require a rebuild. The SDK never passes Rust trait objects across a shared library boundary.

## Install a single update

Use a private directory controlled by the application or service account. Set `STREAMING_MODULES` to the absolute path of a JSON file there, in both the updater and the app environment. Each entry pins one source and the **32 raw bytes of its Ed25519 public key in hex**. Obtain the key independently from a trusted distributor. A native publisher can run code with all application privileges. Never accept keys or source configuration from a community feed. Without a configured source the app uses its bundled defaults and makes no module requests.

```json
{
  "client.input": {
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

Status shows the selected version for the next launch. Restart the host or start a new viewer process when convenient. Running sessions are never restarted by these commands. Verification repeats before use. Invalid local data falls back to bundled defaults. Rollback selects the previous verified version, then the bundled one. Network updates cannot reinstall a rolled-back release. Publish a higher version to roll forward. If native initialization fails, roll back before retrying. Keep old artifacts until no process uses them.

## Publish one module

Run from this directory. The **Build a module** GitHub workflow produces individual Linux artifacts for signing. Alternatively, build just the implementation that changed locally.

```sh
cargo run --locked -p streaming-input --features updates --example input-map -- export client.input > client.input.json
bash build-codecs.sh host.encode out
bash build-codecs.sh client.decode out
cmake -S client/core-vrr -B out/core-vrr -DCMAKE_BUILD_TYPE=Release
cmake --build out/core-vrr
cmake -S client/core-repair -B out/core-repair -DCMAKE_BUILD_TYPE=Release
cmake --build out/core-repair
```

Use the target distribution's FFmpeg, GPU and SDL development libraries. Keep the release signing key outside the repository and release directory. Use a stable semantic version strictly higher than both the bundled version and the last release for that module. Pass `any` for input data and the application's Rust target triple for a native module.

```sh
python3 publish.py out/feed/client.input /private/input.pem client.input.json client.input sdl-vk/1 any 0.1.1
python3 publish.py out/feed/host.encode /private/encoder.pem out/host.encode.so host.encode vibe-ffmpeg/1 x86_64-unknown-linux-gnu 0.1.1
```

Publish the digest file before replacing `latest.json`. The signing tool uses OpenSSL Ed25519. The verifier checks the exact signed manifest, ID, contract, platform, size, stable version and digest before activation. A new ABI or new permissions require an app release.

## Verify

```sh
cargo test --workspace --all-features --locked
cargo build --locked -p streaming-input --features updates --example input-map
python3 -B test-input.py target/debug/examples/input-map
python3 -B smoke.py /path/to/moonlight-7 /path/to/vibeshine-core /path/to/Tsuki/client/assets/sweep-720p.h264au out
```

The last command uses the four Linux artifacts built above, glibc loader diagnostics, temporary keys and a local repository. It checks actual library loads, H.264 encoding, video playback fixtures, rejection of invalid releases, rollback and unchanged executable hashes.
