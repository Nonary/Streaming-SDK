# Add plugin management to an existing client

Use [`streaming-plugins`](Cargo.toml) on its own. Your application keeps its
networking, decoder, input loop, clock and renderer. The SDK supplies discovery,
repository management, settings, conflict resolution, loading and cleanup.
Only connect the stages your app supports. The [example viewer](../examples/plugin-only)
receives H.264 over TCP, decodes it with FFmpeg and passes each picture to the
SDK. Its only SDK link is the plugin manager.

| Integration | What to use |
| --- | --- |
| Rust | Add `streaming-plugins = { path = "sdk/plugins" }` to `[dependencies]`. Start with [`Manager`](src/lib.rs). |
| C and C++ | Include [`plugin_manager.h`](../client/include/plugin_manager.h) and link `streaming_plugins`. See [viewer.c](../examples/plugin-only/viewer.c). |
| Launcher or settings UI | Ship `streaming-plugin-manager`. [Qt Core](../client/qt/README.md) and [Python](../client/examples/providers/settings.py) clients are included. |
| Existing SDK player | Use `Client::plugins()`. The [player](../runtime/README.md) and Tsuki already register their linked providers. |

## Build and try the manager

From the SDK root, use a current Rust toolchain, a C compiler and OpenSSL
development files. The default build has no player, transport, SDL or FFmpeg
dependency. Only the example uses FFmpeg for decoding. The optional
`player-modules` feature adds the SDK player's linked module update commands.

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

```rust
use streaming_plugins::{Manager, Paths, Result};

fn show_catalog() -> Result<()> {
    let manager = Manager::new("org.example.viewer", "1.0.0", Paths::default())?;
    let state = manager.state()?;
    println!("{}", state["available"]);
    Ok(())
}
```

Use a stable application ID and a semantic version. Desktop defaults locate
`core-plugins` beside the executable. If the launcher lives elsewhere, pass
the **same** ID, version and absolute directories in both processes. Use
`Paths::private_data` for the app's writable data root and
`Paths::bundled_plugins` for trusted package code. Both directories must
already exist. Use `--private-data` and `--bundled-plugins` with the helper.
On Android supply the app's files directory and its native package directory.
An explicit private data root also isolates apps sharing a portable package.

Call `Manager::request` or `m7_plugins_request` with the arguments after
`plugins manage`. Each returns one JSON document on success. The CLI may
emit progress lines before the final reply, so check its final `ok` field.
Run management calls away from the frame loop.

| Operation | Rust method | Request arguments |
| --- | --- | --- |
| Read catalog, settings and choices | `state` | `state` |
| Inspect a publisher | `preview_repository` | `preview ADDRESS` |
| Approve a reviewed fingerprint | `trust_repository` | `trust ADDRESS FINGERPRINT` |
| Refresh or remove a repository | `refresh_repository`, `remove_repository` | `refresh ADDRESS`, `remove-repo ADDRESS` |
| Install a signed operation | `install` | `install moonlight:collection moonlight.shadow-lift` |
| Toggle, update or remove it | `set_enabled`, `update`, `uninstall` | `enable ID`, `disable ID`, `update ID`, `uninstall ID` |
| Save overrides or restore defaults | `save_settings` | `save-settings OWNER REVISION JSON` |
| Resolve a conflict | `choose` | `choose CLAIM PROVIDER_ID` |

`state()` returns the catalog directly. JSON requests wrap it under `state`.
Use `settings.pages` to build controls. Submit the complete override map for
one page with its current revision. Send `{}` to reset. On `stale_settings`,
reload and let the user review the change. The [Qt Quick settings form](../client/qml/Moonlight/Ui/SettingsForm.qml) renders these fields. Use `choices` for conflicting
providers. Release C replies with `m7_plugins_free` and read errors on the
calling thread with `m7_plugins_error_code` and `m7_plugins_error`.

The offline collection and community repositories distribute signed data
operations. Installs start disabled. Native libraries run with the application's
privileges and come from its trusted package or a separately configured
[distributor update](../modules/README.md). Metadata requests do not run
provider entry points. `Manager::module`, `m7_plugins_module` and `modules list`
expose module updates separately. Only use `plugins check-media` and
`plugins check-pacing` on trusted packages. They explicitly load native code.

## Let plugins call or replace an existing implementation

Keep your streaming loop. For a stage the app already implements, expose a
thin [media table](../client/include/media_provider.h) adapter such as
[the viewer's brightness filter](../examples/plugin-only/owner.h). Your
existing implementation stays linked into your application.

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
  adapter borrows your SDL2 OpenGL or GLES renderer, or a D3D11 device.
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
