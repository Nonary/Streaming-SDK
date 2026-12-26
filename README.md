# Streaming SDK

See [plugin dependencies and authority](plugins.md) for GitHub sources, public APIs, operation claims and release locks.

Build plugins for [Amaterasu](https://github.com/Nonary/Amaterasu) and [Tsuki](https://github.com/Nonary/Tsuki). Each application pins this repository as its `sdk` submodule. Start from the revision used by the application you target.

| Extension | Where to start |
| --- | --- |
| Host permissions, paired routes, session hooks, capture or encoding | [Amaterasu host SDK](host/README.md) and [Rust examples](host/examples) |
| Client rendering, filters, input, sessions, timing or launcher UI | [Tsuki client SDK](client/README.md) and [native examples](client/examples) |

The two Rust packages have independent manifests and lockfiles. The host crate retains its `vibeshine-sdk` name for compatibility. A host plugin that handles a client request runs on Amaterasu. A viewer plugin runs on Tsuki. Paired extensions should document their wire format and test both ends together.

See [linked launch targets](launch-targets.md) for a paired provider, local actions and optional resource claims.

Choose individual built-ins and publish signed updates for a single module with the [module guide](modules/README.md).

## Development

Run each suite from this repository root.

```sh
cargo test --manifest-path host/Cargo.toml --workspace --all-features --locked
cargo test --manifest-path client/Cargo.toml --locked
sh client/test-headers.sh
```

Publish an SDK commit before updating either application. In each consuming repository, run `git -C sdk fetch origin`, check out the chosen commit inside `sdk`, run the application's tests, then commit the `sdk` pointer. Avoid tracking a moving branch in builds.

The initial host interfaces come from [Amaterasu](https://github.com/Nonary/Amaterasu/tree/d5fe4a77bd558a815d7dc190b45f10696856af2f/vibeshine_sdk). The client interfaces come from [Tsuki](https://github.com/Nonary/Tsuki/tree/cde167a1c1c82ee3c6120756cb953028ddaec7c4). See the [original UI license](client/qml/LICENSE) and [stream compatibility license](client/include/STREAM-COMPAT-LICENSE.txt).
