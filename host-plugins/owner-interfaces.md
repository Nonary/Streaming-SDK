# Use an existing host operation with signed plugins on Linux

Expose a typed service when the host wants signed workers to decorate or
replace a small operation, such as choosing a bitrate. Keep frame buffers,
leases and latency-sensitive calls in the host's streaming loop. Use
[linked operations](README.md) for those calls. The interface broker carries
bounded, serialized method inputs and replies.

## Register the implementation

Give the SDK an adapter for an existing function. The factory runs only if
the operator selects it. The example grants this provider no outbound
services. Each consumer still needs its own method grant.

```rust,no_run
use std::path::Path;
use streaming_host_plugins::{
    Error, Manager,
    interfaces::{Grant, SessionInterfaces},
    sdk::interfaces::{Method, worker::Router},
    services::NetworkHost,
    session_config::{self, Builtins},
};

const RATE: Method<u32, u32> = Method::new("example.video", 1, 0, "bitrate");

fn configure(path: &Path, manager: Manager, network: NetworkHost,
             choose_kbps: impl Fn(u32) -> u32 + Send + 'static)
             -> Result<SessionInterfaces, Error> {
    let mut providers = Builtins::new();
    providers.register("owner.video", RATE.interface, RATE.major, &[], move |_, _| {
        let mut router = Router::new(RATE.interface, RATE.major, 0);
        router.add(RATE, move |_, requested, decision| {
            Ok(decision.fulfill(choose_kbps(requested)))
        })?;
        Ok(router)
    })?;
    session_config::load_with_builtins(path, manager, network, providers)
}

fn bitrate(graph: &SessionInterfaces, requested: u32) -> Result<u32, Error> {
    let grants = [Grant::method(RATE)];
    let caller = graph.builtin("stream", &grants)?;
    Ok(RATE.call(&caller, &requested)?)
}
```

Use `RATE.call_reported` when the caller needs the decision, fallback
explanation or audit ID. Stream admission and termination stay with the host.

Startup runs on the provider's supervised thread. Use the factory's
`ProviderContext` for resource claims and cleanup. A thread-affine engine can
supply a handle to its own bounded command queue. If a call is already on that
engine thread, avoid waiting on a request to the same thread.

## Choose the provider and layers

Start with the owner alone by omitting `layers`. This configuration adds a
signed decorator to just the `bitrate` operation.

```json
{
  "providers": [{
    "interface": "example.video",
    "major": 1,
    "builtin": "owner.video",
    "layers": [{
      "package": {
        "id": "example.limit",
        "executable": "limit.worker",
        "pinned_key": "publisher.pem",
        "signature": "limit.sig"
      },
      "operations": ["bitrate"]
    }]
  }]
}
```

To replace the owner, change the provider's `"builtin": "owner.video"` to
`"package": {"id":"example.alternate","executable":"alternate.worker","pinned_key":"publisher.pem","signature":"alternate.sig"}`.
Keep the method and the caller unchanged. Layers run outermost first. Each
can forward once, inspect or change the reply, or answer directly. Reuse the
original reply to preserve its disposition and audit ID.

Each route names one source. A built-in name must match the interface and
major approved by the host. Only signed packages accept `media` and `access`
in the operator configuration. The CLI and `session_config::load` accept
signed providers only. Package discovery also includes the signed layers of
built-ins. If a required layer is unavailable, the broker reserves the
affected operations or rejects the graph. A failed signed replacement never
implicitly switches to the owner. Build a new graph to change selection.
A host running as root must also configure an explicit non-root `worker_account`
with `uid` and `gid` for the graph.

[The runnable fixture](tests/owner_interfaces.rs) uses a private temporary
directory and two signed workers. From the SDK root on Linux with Bubblewrap
and working namespaces, run

```sh
STREAMING_SDK_REQUIRE_BWRAP=1 cargo test --locked --manifest-path host-plugins/Cargo.toml --test owner_interfaces
```
