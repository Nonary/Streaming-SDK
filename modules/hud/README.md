# Signed HUD presentation

The SDK's built-in SDL, PyroWave Vulkan and DXGI renderers use `client.hud`
(`hud-presentation/1`). A release can replace the default row order, scale,
graph selection, stream text, compact policy and capture-latency text.
Non-default user layouts take precedence. A third-party `video-render/2`
provider owns its own output.

Use [the C interface](../client/hud_provider.h) to build a native module.
The layout callback writes a validated `stats-layout/1` document. The formatting
callback receives an immutable sample plus a copy of the current renderer text.
For a hosted viewer the bundled loss and latency rows use the remote client’s
delivery report. A formatter can read `M7HostedHudSampleV1.remote` when
`sample->size >= sizeof(M7HostedHudSampleV1)`. The original sample’s
`stats` still measures the local stream. After three seconds without a report
the formatter gets the original sample and the rows return to local metrics.
Keep measurements and their endpoints together. The renderer owns the timing
history, graph rasterization, graphics resources, refresh rate and output
surface. Neither callback receives a graphics device or a presentation hook.
The module runs with the player's privileges. Only trust a native publisher.

## Build and select a release

From the SDK root, compile [the compact presentation](compact.c) for Linux.
Get the contract, target and bundled version from `tsuki modules list`.
Use a newer version than the bundled and previously installed versions.

```sh
cc -std=c11 -O2 -fPIC -shared modules/hud/compact.c -o compact.so
python3 -B modules/publish.py /path/to/feed /private/hud.pem compact.so \
    client.hud hud-presentation/1 x86_64-unknown-linux-gnu 0.1.1
```

Configure [the signed source](../README.md#install-a-single-update) for
`client.hud`, using the same absolute `STREAMING_MODULES` path for both the
CLI and the player. Use an application-controlled directory for the selection.

```sh
tsuki modules check client.hud
tsuki modules update client.hud
tsuki demo-video --stats
tsuki modules rollback client.hud
```

Selection happens when opening the renderer. An active session retains its
library until the raster thread closes. A missing export, invalid signature or
malformed layout falls back to the packaged HUD. Invalid formatter output
restores packaged text for that session while retaining its validated layout.

Run `bash scripts/check-sdl-hud.sh` to verify live-sample formatting and both
SDL and Vulkan pixel paths in memory. On Linux, run
`python3 -B runtime/tests/test-hud-update.py /path/to/tsuki` to sign
a temporary provider and check selection and rollback against the same player.
