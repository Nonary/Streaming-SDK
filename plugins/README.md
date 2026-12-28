# Add plugin management to an existing client

Keep your networking, decoder, input loop, clock and renderer. Use the
[common C API and language bindings](../abi/README.md) for discovery,
repositories, settings, conflict resolution and native providers. Connect
only the stages your app supports.

| Integration | What to use |
| --- | --- |
| Existing viewer | Use [`managers`](../abi/managers.md#client) for administration and [`native`](../abi/native.md) for registration and playback stages. |
| SDK-managed playback | Use [`client` with `plugins.*`](../abi/client.md#runtime-plugin-manager) to work with the player's manager. See the [standalone Rust player](../examples/client/README.md). |
| Standalone C manager | Include [`plugin_manager.h`](../client/include/plugin_manager.h) and link `streaming_plugins`. The [external viewer](../examples/plugin-only/viewer.c) uses this smaller library with its own TCP and FFmpeg loop. |
| Launcher or settings UI | Ship `streaming-plugin-manager`. [Qt Core](../client/qt/README.md) and [Python](../client/examples/providers/settings.py) clients are included. |

## Link the common API

From the SDK root, build the viewer manager without the full player.

```sh
cargo build --locked --manifest-path abi/Cargo.toml --no-default-features --features viewer-managers
```

Add `viewer-modules` for built-in component updates or `compositor` for the
SDK drawing adapter. C and C++ callers can include
[`streaming_sdk.h`](../abi/include/streaming_sdk.h) and link `streaming_abi`.
Use [`streaming-sdk`](../abi/bindings/rust/README.md) in Rust. The dependencies
below assume a checkout at `sdk/`. If your app uses a Cargo workspace, add
the checkout to its `exclude` list. Put the [shared library](../abi/bindings/rust/README.md#link-a-shared-library)
on your build and runtime search paths.

```toml
[dependencies]
streaming-sdk = { path = "sdk/abi/bindings/rust" }
serde_json = "1"
```

For [embedded symbols](../abi/bindings/rust/README.md#embed-the-runtime), enable
`embedded` on `streaming-sdk`, add `streaming-abi` with the same viewer features
and include `extern crate streaming_abi as _;` in the application. Both
configurations use the same C entry points.

## Build and try the manager

Use a current Rust toolchain, a C compiler and OpenSSL development files.
The standalone C library has no player or transport dependency. The optional
[desktop companion](companion/src/main.rs) calls the Rust binding and embeds
the common C API with `viewer-managers`. This includes the base SDK's timing
and packet libraries. Neither build requires the player, SDL or FFmpeg. The
example uses FFmpeg to decode video. Enable `player-modules` for the player's
linked module update commands.

```sh
cargo build --manifest-path plugins/Cargo.toml --workspace --locked
plugins/target/debug/streaming-plugin-manager \
  --app-id org.example.viewer --app-version 1.0.0 plugins manage state
python3 examples/plugin-only/check.py \
  --library plugins/target/debug/libstreaming_plugins.so \
  --helper plugins/target/debug/streaming-plugin-manager
```

The commands use Linux filenames and Cargo's default target directory. See
the [example instructions](../examples/plugin-only/README.md) for Windows,
macOS and Android. Build just the C library with `-p streaming-plugins-c` in
place of `--workspace`. The helper is optional for in-process management.

## Manage a profile

Use the [common API](#link-the-common-api) to inspect the viewer's catalog.

```rust
use streaming_sdk::{Endpoint, Result, catalog};

fn main() -> Result<()> {
    let config = br#"{"kind":"client","id":"org.example.viewer","version":"1.0.0"}"#;
    let mut manager = Endpoint::open(catalog::DOMAIN_MANAGERS, config)?;
    let reply: serde_json::Value =
        manager.call_json(catalog::METHOD_MANAGERS_REQUEST, &["state"])?;
    println!("{}", reply["state"]["available"]);
    manager.close()
}
```

Use a stable application ID and a semantic version. Desktop defaults locate
`core-plugins` beside the executable. If the launcher lives elsewhere, pass
the **same** ID, version and absolute directories in both processes. Use
`private_data` for the app's writable data root and
`bundled_plugins` for trusted package code. Both directories must
already exist. Use `--private-data` and `--bundled-plugins` with the helper.
On Android supply the app's files directory and its native package directory.
An explicit private data root also isolates apps sharing a portable package.

On the `managers` endpoint, call `request` with the arguments after
`plugins manage` as a JSON array of strings. The standalone C manager takes
the same arguments through `m7_plugins_request`. The CLI may
emit progress lines before the final reply, so check its final `ok` field.
Run management calls away from the frame loop.

| Operation | Request arguments |
| --- | --- |
| Read catalog, settings and choices | `state` |
| Inspect a publisher | `preview ADDRESS` |
| Approve a reviewed fingerprint | `trust ADDRESS FINGERPRINT` |
| Refresh or remove a repository | `refresh ADDRESS`, `remove-repo ADDRESS` |
| Install a signed operation | `install tsuki:collection tsuki.shadow-lift` |
| Toggle, update or remove it | `enable ID`, `disable ID`, `update ID`, `uninstall ID` |
| Save overrides or restore defaults | `save-settings OWNER REVISION JSON` |
| Resolve a conflict | `choose CLAIM PROVIDER_ID` |

Read the catalog under `state` in the reply. The [repository API](../abi/repository.md)
also exposes individual methods for these operations.
Use `settings.pages` to build controls. Submit the complete override map for
one page with its current revision. Send `{}` to reset. On `stale_settings`,
reload and let the user review the change. The [Qt Quick settings form](../client/qml/Moonlight/Ui/SettingsForm.qml) renders these fields. Use `choices` for conflicting
providers. In the standalone C manager, release replies with `m7_plugins_free` and read errors on the
calling thread with `m7_plugins_error_code` and `m7_plugins_error`.

The offline collection and community repositories distribute signed data
operations. Installs start disabled. Native libraries run with the application's
privileges and come from its trusted package or a separately configured
[distributor update](../modules/README.md). Metadata requests do not run
provider entry points. The `module` method, `m7_plugins_module` and `modules list`
expose module updates separately. Only use `plugins check-media` and
`plugins check-pacing` on trusted packages. They explicitly load native code.

For a single report across the package, call `module_updater` with `["status",null]` or run
`modules updater status`. The companion returns one JSON document. Each
operation uses the same release names and validators as `modules list`.
Run `modules updater check [ID]` or `modules updater update [ID]` on a worker.
Omitting the ID targets all configured modules. Roll back an individual
selection with `modules updater rollback ID`. Use `modules updater policy`
with `off`, `check` or `install` to choose the [SDK schedule](../modules/README.md).
Call `modules updater tick` when the app opens and periodically while it runs.
The SDK determines when work is due. Running sessions keep their selections.

## Let plugins call or replace an existing implementation

Keep your streaming loop. For a stage the app already implements, expose a
thin [media table](../client/include/media_provider.h) adapter such as
[the viewer's brightness filter](../examples/plugin-only/owner.h). Your
existing implementation stays linked into your application.

`video-render/2`, `video-repair/2`, `video-draw/2` and `video-source/2` lend
SDL 3 objects. Their tables are the same as in version 1, which lent SDL 2
objects. To update a plugin, build it against SDL 3 or without SDL and change
the contract in its binding and its table. A plugin that links SDL 2 is refused.

With the common API, open a [native endpoint](../abi/native.md) with the
same ID and version. [Register linked providers](../abi/native.md#linked-providers-and-resource-lifetimes)
with `register.media` or `register.pacing` before selecting them. Use named
resource slots for native getters, devices and owners. Approve native loads
through `native.authorize` only for trusted packages. Use `media.open` and
`media.close` around a stream, or `pacing.load` and `pacing.unload` around
the presentation policy.

To include the registrations in your settings UI, export `viewer` from
`native` **after** registration. Open `managers` with
`{"kind":"client"}` and this [shared service](../abi/managers.md#shared-owners).
Each thread opens its own endpoint. For SDK-managed playback, use the
[player registration options](../abi/client.md#linked-application-media).

### Standalone manager and backend contracts

The [manager implementation](src/lib.rs) and the standalone C viewer use the
following provider interfaces.

1. Before management or playback, register the binding JSON and the table
   getter using `Manager::register_media` or `m7_plugins_register_media`.
   Use one default per contract, a unique ID in its family, and a semantic
   version for compatibility checks. Use normal `settings` and `claims`,
   omitting `library` and `supports`. Duplicate bindings fail. Registration,
   discovery and settings edits never call the getter. Preflight and loading
   check the selected tables against the usual ABI and binding identity.
2. Open the stage once per stream. Use `Manager::open_for` or
   `m7_plugins_open_for` to lend your live stream object to your adapter.
   Only the linked implementation gets the extended `OwnerOpen` /
   `M7OwnerOpenV1` request. Check its size before reading `owner`. Keep
   the object alive until close, and keep the getter, table, strings and
   code available to every manager clone and session. Ordinary `open`
   works for a provider that needs no stream pointer.
3. Dispatch through the selected chain once. A compatible package can
   declare `"supports": {"core.video-filter.viewer": "^1"}` and use
   [`m7_support_v1`](../client/include/support_provider.h) to receive
   your provider's table and the context its `open` returned. A competing
   provider uses the normal `choices` and `choose` flow. While a conflict
   awaits a choice, the registered default keeps the claim. Choosing the
   replacement skips the original callbacks. Choosing the default restores
   its compatible decorators.

This works for composable `M7MediaV1` contracts. Filters, draw effects and
desktop input support decorators. Drawing and desktop input use their normal
per-claim resolution, and shared observers can run together. Exclusive
contracts such as decode and render support replacement. The paired host
and session providers, client protocol and UI have separate interfaces.

For a linked `video-pacing/1` policy, use `Manager::register_pacing` or
[`m7_plugins_register_pacing`](../client/include/plugin_pacing.h) with the
existing `M7GetPacingV1` getter. Supply `M7ConfigurePacingV1` when the
binding declares settings. The getter must return a complete `M7PacingV1`
table. Use a distinct ID such as `core.vrr.presenter`. Compatible decorators
can replace individual callbacks and leave the rest to your policy. Load
through `Manager::pacing` or `m7_plugins_pacing_load` to apply the same
saved choices and settings as packaged policies.

Pacing supports one loaded stack per 64-bit process and one active policy
at a time. Run the stack on the presenter thread. Join any HUD worker,
close the policy, then release the stack. A linked planner supplies its
table directly and has no library path for separate playout exports.
See the [standalone presenter](../examples/plugin-only/owner_pacing.c).

For an audio or desktop implementation with `M7_LOCAL_FEEDBACK_SOURCE`, use
`register_media_with_feedback` or `m7_plugins_register_media_with_feedback`.
Supply your existing poll callback alongside the table getter. Poll an
enabled provider with `Session::poll_local_feedback` or
`m7_plugins_poll_local_feedback` after accepted audio or focused input.
The SDK limits requests to 1–250 ms. Your app owns focus and pad selection.

Registrations are local to a manager and its subsequent clones. A separate
launcher should route requests through the app or register the same defaults
in its own process to see those settings and choices. The stock companion
cannot discover code linked into a different executable. The existing
`with_builtins` catalog API remains available for the SDK player.

See the [C viewer test](../examples/plugin-only/check.py) and
[Rust stream lifetime test](tests/linked_media.rs) for complete integrations.

## Connect the hooks you need

The table lists common API methods by domain. The standalone interfaces
below use the same provider contracts.

| Stage | Methods |
| --- | --- |
| Filters and extra presentations | [`native.media.filter` and `native.media.layer.*`](../abi/native-layers.md) |
| Controller input and remapping | [`native.media.pad.*`](../abi/native-pads.md), `managers.managed` and `repository.face.apply` |
| Drawing and pacing | [`native.draw.*`](../abi/native.md#complete-compositor) and [`native.pacing.*`](../abi/native-pacing.md) |
| Audio and data | [`native.media.audio.*` and `native.media.data.*`](../abi/native-outputs.md) |
| Session providers and hooks | [`native.media.stream.*`](../abi/native-stream.md) and [`native.media.hook.*`](../abi/native-observations.md) |

* **Filters** — Open `video-filter/1` once per stream. Pass each writable,
  tightly packed planar frame to `Session::filter` or `m7_plugins_filter`.
  A signed luma operation runs before the native chain, even with zero
  selected native providers. An empty chain passes frames through.
  Discard a failed frame. A failing wrapper can fall back on the next one.
* **Controller remapping** — Snapshot `Manager::managed(true)` or
  `m7_plugins_face_map` once. Apply the map to the Moonlight button mask
  after handling local shortcuts. Your input backend still polls the pad.
* **Drawing** — Use [`plugin_draw.h`](../client/include/plugin_draw.h)
  after drawing the picture and before the HUD or swap. The optional
  adapter borrows your SDL 3 OpenGL or GLES renderer, or a D3D11 device.
  Custom graphics backends supply their own [draw contract](../client/include/draw_provider.h).
* **Pacing** — [`plugin_pacing.h`](../client/include/plugin_pacing.h)
  loads the policy table for your presenter. The native pacing ABI supports
  one active stack per 64-bit process.
* **Other native media contracts** — `Manager::open` or `m7_plugins_open`
  resolves a contract and opens its selected providers. Use the returned
  tables and contexts as specified by the [C interfaces](../client/include).
  Your application supplies the matching device, buffers and callbacks.

Keep session calls on the opening thread and close before destroying borrowed
devices. A live session retains its settings and provider libraries. Open a
new session to pick up changes. No hook replaces your transport or starts
playback. The [full client](../runtime/README.md) wires all stages together
for applications that want the SDK to own playback.
