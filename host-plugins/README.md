# Add plugins to an existing host

Use `streaming-host-plugins` in trusted host code. Keep your capture devices,
frame types, encoder, input handling, session decisions and transport. A linked
plugin uses the [provider interfaces](../host/README.md) or a scoped callback.
Only the host receives the manager and database.

Add the SDK as a submodule at `sdk` and use one dependency.

```toml
[dependencies]
streaming-host-plugins = { path = "sdk/host-plugins" }
```

The [standalone host](../examples/host-plugins/README.md) streams its own
frames over TCP. The [C header](capi/include/streaming_host_plugins.h) covers
settings, snapshots and signed local updates for hosts in other languages.

## Connect one hook

Open a private SQLite file in an existing application data directory. Use a
separate database per application profile. Register trusted linked plugins at
startup, then open one stack per stream on the thread that owns the buffers.

```rust,no_run
use std::path::Path;
use streaming_host_plugins::{
    Error, Manager, sdk::{outcome::Decision, settings::Field},
};

fn example(path: &Path, pixels: &mut [u8]) -> Result<(), Error> {
    let manager = Manager::open(path)?;
    let mut filters = manager.stage::<[u8]>();
    filters.register("example.gain", "Brightness",
        [Field::integer("gain", "Gain", 8, 1..=32)],
        |settings, _context| {
            let gain = settings.get::<u8>("gain")?;
            Ok(move |frame: &mut [u8], result: &mut Decision| {
                for byte in frame {
                    *byte = byte.saturating_add(gain);
                }
                result.fulfill(Ok(()))
            })
        })?;

    // On an operator's enable action, use the revision they reviewed.
    let page = manager.entry("example.gain")?;
    manager.set_enabled(&page.id, page.snapshot.revision, true)?;

    let mut hooks = filters.open();
    // Call on each writable frame before handing it to your encoder.
    hooks.process(pixels)?;
    Ok(())
}
```

`Stage<T>` accepts any application type, including slices. Its enabled switch
defaults to off. Opening reads settings once. Later edits take effect on the
next open. Processors run in registration order. Use `context.defer_cleanup`
for partial initialization and shutdown. Check `skipped()` for startup
failures. On a processing error discard the partially modified item or restore
a clean copy. The failed hook retires and the rest are available for the next
item. Rust panic containment requires unwinding. Only run trusted code in process.

## Manage settings and updates

| Task | SDK entry point |
| --- | --- |
| Register an existing plugin with its own schema | `register_builtin(id, schema)` returns a read-only `Reader` scoped to that ID |
| Display controls | `catalog()` or `entry(id)` returns the schema, revision, values and any invalid fields |
| Save selected fields | `save(id, revision, edits)` or `set_enabled(id, revision, enabled)` for a declared Boolean switch |
| Read runtime values | `Reader::snapshot()` or the host's `snapshot(id)` refuses invalid stored overrides |
| Open a signed update queue | `updates(inventory)` for local repositories, `updates_with_https(inventory, get)` for host-managed HTTPS |
| Supply existing session or provider hooks | `extensions::Extensions` and the re-exported `sdk` provider contracts |

Use `Manager::new(database)` when the host already owns an SDK database.
Clones share the catalog. The host authenticates its settings UI, validates
application-specific edits, and supplies trusted paths, keys and grants. On
`Conflict` refresh the page and ask the operator to review newer values.
`invalid_fields` identifies values that must be corrected before activation.
The toggle edits a setting. The managed stage observes it automatically.
Other existing plugins decide how to use their settings.

Create one queue and clone it for the UI and service timer. The default
automatic policy is off. Call `tick()` about once per minute when scheduling
is wanted. Poll `status()` until `busy` clears and inspect per-package errors.
A manual `Check` discovers offers. `Download` verifies and caches an offer.
`Install` selects the verified release for a future launch. Running code
keeps its current version. The host chooses when to reopen or restart.

```rust,no_run
use std::path::Path;
use streaming_host_plugins::{Manager, Error, queue::{Action, Inventory, PackageUpdates}};

fn check(manager: &Manager, path: &Path) -> Result<PackageUpdates, Error> {
    let queue = manager.updates(Inventory::from_config(path)?)?;
    queue.request(Action::Check, None)?;
    Ok(queue)
}
```

An operator-owned `inventory.json` can name multiple bundles. On Linux it
can also reference existing `sessions` and `observers` files by path arrays.
Relative file names resolve beside their containing configuration.

```json
{"bundles":{"example-host":"bundle.json"}}
```

Each `bundle.json` pins an Ed25519 public key, base version, private writable
storage directory and an absolute repository path or HTTPS URL.

```json
{
  "pinned_key": "publisher.pem",
  "updates": {"version":"1.0.0","directory":"store","repository":"/srv/releases"}
}
```

Publish from a separate machine with Python 3 and OpenSSL 3. Keep the signing
key on that machine. Use the platform and architecture returned by
`updates::Package::target()`, for example `example-host/linux-x86_64`.

```sh
python3 host-plugins/tools/publish_plugin_update.py --bundle releases example-host linux-x86_64 2.0.0 host.bundle publisher.key
```

Omit `--bundle` for a Linux worker. An application bundle is opaque to
the SDK. At startup use `Package::bundle_named(id, config)?.installed_bundle()?`
to recheck the selected file, then apply your own deployment policy. No
repository supplies local paths, privileges or network grants. An HTTPS
callback must enforce the host's TLS, timeout, size and network policies.

Distribution libraries linked by the host use the separate
[native module updater](../modules/README.md) for selection and rollback.
The package queue manages signed host bundles and Linux workers.

## Add more hooks when needed

- **Session events and providers** — Register `add_session_hooks` or
  `add_stream_hooks` on `extensions::Extensions`. Call `begin` with negotiated
  stream information and a deadline. Retain the watch for that generation.
  Apply only the bindings that match your providers. Keep session policy,
  authentication and transport in the application.
- **Linux capture metadata** — `observers::CaptureObservers::load_with_settings`
  loads pinned, signed observers. Pass `Observation` values to `observe` from
  the existing capture loop. [The worker test](tests/signed_observer.rs)
  shows a real isolated observer, live updates and a fresh launch.
- **Linux session workers** — `session_config::load` takes the trusted
  configuration, a manager clone and a `services::NetworkHost`. Register the
  monitor before sharing the graph and use `Extensions::attach_graph` for
  session hooks. The host supplies its audit sink and authorizes each capability.

Settings, linked stages, session hooks and signed bundle management work
on Linux, Windows, macOS and Android. Android apps supply private writable
paths. The isolated native worker launcher requires Linux, Python 3,
Bubblewrap and usable namespaces. Other platforms never silently launch
these workers in process. The `amaterasu-protected-state` feature is reserved
for deployments that provision Amaterasu's protected storage service.

## C and C++ hosts

Build `cargo build --manifest-path host-plugins/Cargo.toml -p streaming-host-plugins-c --locked`
from the SDK root. Link `streaming_host_plugins_c` and include
`streaming_host_plugins.h`. Register linked schemas, read snapshots before
entering the frame loop and invoke your own plugin code. Release owned JSON
with `streaming_host_plugins_free`. The C queue supports local repositories.
See the [C host](capi/tests/standalone_host.c) and [signed update
test](capi/tests/signed_updates.py).
