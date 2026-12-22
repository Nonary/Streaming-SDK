# Build a client provider from an SDK archive

Use a Linux host distribution that supports `vibeshine.client-protocol` major 2 and its matching `vibeshine-module-state` executable. This example uses Rust 2024, OpenSSL 3, Python 3, Linux user namespaces and Bubblewrap with `--disable-userns` and `--ro-bind-data`. Run the example as a non-root user. The operator supplies the trusted public key and approves the configuration.

SDK 0.7 uses the same client protocol major as 0.4 through 0.6. See the [0.7 migration notes](README.md#moving-from-06-to-07) for conditional cancellation, object metadata and initial video repair. Use a matching host and rebuild any participating layers for [live stream reads](README.md#moving-from-05-to-06), opt-in operation availability, timing, standard report inputs, byte ranges, periodic adjustments or confirmed replies. See the [migration notes](README.md#moving-from-04-to-05). The [Workshop example](examples/client_dialect.rs) keeps connection state and implements its own policy using these hooks.

## Build without host sources

Start in a fresh directory containing the verified `vibeshine-sdk-0.7.0.crate`. The archive includes worker examples, types, defaults and the router. Use the packaged directory as a path dependency. This workflow does not require a public registry entry for the SDK.

```sh
tar -xzf vibeshine-sdk-0.7.0.crate
mkdir -p example/src
cp vibeshine-sdk-0.7.0/examples/client_primary.rs example/src/main.rs
cat > example/Cargo.toml <<'TOML'
[package]
name = "example-client"
version = "0.1.0"
edition = "2024"

[dependencies]
serde_json = "1"
vibeshine-sdk = { path = "../vibeshine-sdk-0.7.0", version = "=0.7.0", features = ["worker"] }
TOML
cargo generate-lockfile --manifest-path example/Cargo.toml
cargo build --manifest-path example/Cargo.toml --locked --target-dir output
```

Edit the copied provider. The [protocol trait](src/client.rs) defines callbacks. The router publishes a descriptor and enforces the incoming operation. Use stable manifest operation names and return a fulfilled decision on success. Use a log-safe SDK warning on a failed or degraded request. The provider does not receive the pairing proof, certificate or stream key.

## Verify a local development package

This example assumes `vibeshine-module-state` is on PATH. Use an empty working directory for each new signing identity. Retain the private key with the developer. Only distribute the operator folder after checking its contents. Production operators must verify the pinned public key independently of the package.

```sh
umask 077
mkdir operator
cp output/debug/example-client operator/worker
openssl genpkey -algorithm ED25519 -out development.key
openssl pkey -in development.key -pubout -out operator/plugin.pem
vibeshine-module-state signing-input example.orchard operator/worker > message
openssl pkeyutl -sign -rawin -inkey development.key -in message -out operator/plugin.sig
cat > operator/client.json <<'JSON'
{
  "providers": [{
    "package": {
      "id": "example.orchard",
      "pinned_key": "plugin.pem",
      "signature": "plugin.sig",
      "executable": "worker"
    },
    "interface": "vibeshine.client-protocol",
    "major": 2
  }]
}
JSON
vibeshine-module-state run-interfaces check.sqlite operator/client.json
```

The last command verifies and starts the provider for the interface handshake, then exits. It does not pair a device. Rebuild and re-sign the exact executable after any change. Reuse the same pinned publisher and package ID for upgrades that should retain private state.

## Select the worker

Set `VIBESHINE_CLIENT_PROTOCOL` to the absolute path of `operator/client.json` in the operator's service environment before starting the host. Use a disposable test instance for development. An elevated service must select a non-root worker account in its operator configuration. Do not ship the development private key with the host.

* Use a primary for the default protocol, invitation verifier, link formats and approved command bindings. The example shows Orchard's device settings and links in the existing console.
* Use `VIBESHINE_CLIENT_DIALECTS` for an ordered colon-separated list of graphs with explicit selectors. [Workshop](examples/client_dialect.rs) uses this role. It also depends on `serde_json`. The active stream owns its control messages. A matching query selects a provider and never grants a permission.
* Use `VIBESHINE_CLIENT_EXTENSIONS` for paired endpoints or listeners that do not replace the stream protocol. A worker can import another signed service using its own [versioned interface and operation grants](examples/client_profiles.json).
* Use `VIBESHINE_SESSION_MENU` for [session controls](examples/client_menu.rs). The provider declares the labels, aliases, visibility keys and artwork. The host resolves and authorizes the selected session.
* On Linux, `none` disables the primary or the menu in its respective setting. Omitting the variable permits the distribution's compiled default.

On a private monitor launch the host calls `Protocol::plan` separately for the active client protocol and the session menu. The protocol sees its own public query fields, preferences and private context. Its `channels`, `rates`, `video`, `repair_from` and `observe_stream` apply to this connection, subject to the usual grants and negotiation. The menu receives the display request without those client fields or context. Its display choices stay in effect if the protocol returns no usable plan. An unavailable menu plan leaves the requested private display as the fallback. Input-only controls still use their own host path.

The host owns the standard transport, stream admission, user grants and resource lifetimes. An unsupported effect requires a backend with the appropriate authority. A route declaration alone cannot create access to the desktop, a USB device, a file or a network endpoint.
