# Plugin dependencies and authority

Start with the smallest operation your plugin needs to control. A pacing policy can own frame timing while the presenter submits the frame, an effect changes the pixels, and the host captures and encodes independently.

## Identify a plugin

Give each published binding a stable `source` and a semantic `version`. Use a GitHub repository URL for a single plugin or a link to a JSON binding for several plugins in one repository. The owner and repository are case insensitive. The rest of the path is case sensitive. Keep the identity stable across releases. Record the actual revision separately in `commit` as a full 40-digit Git commit ID.

A consumer uses the same URL as the key in `dependencies` or `optionalDependencies`. Values are semver requirements such as `^2.0` or `>=1.9, <2`. The requirement matches the provider's **release**. An API has its own version. For example, this Tsuki drawing plugin lets a compatible optional provider control the viewport while it keeps drawing its own layer.

```json
{
  "id": "core.video-draw.assist",
  "contract": "video-draw/2",
  "name": "Viewing aid",
  "source": "https://github.com/Example/ViewingAid",
  "version": "1.0.0",
  "optionalDependencies": {
    "https://github.com/Example/Tools/blob/main/zoom/plugin.json": "^2"
  },
  "claims": { "picture.view": "exclusive" },
  "yieldTo": {
    "picture.view": "https://github.com/Example/Tools/blob/main/zoom/plugin.json"
  }
}
```

- A missing or incompatible required dependency blocks the consumer. An absent, disabled or incompatible optional provider leaves the consumer on its own fallback. An incompatible version cannot join the same operation stack. Duplicate sources and active dependency cycles are errors.
- `exclusive` allows one owner. `stackable` allows a stack when every participant opts in and the contract can compose that operation. Resolve dependencies before consumers. Use stable IDs for independent ties. The host still controls invocation and lifecycle.
- `yieldTo` releases only the named claim when that direct dependency is active and compatible. The dependency must make its own claim. Declaring a dependency alone never overrides another plugin. The runtime derives incompatibilities from the active claims.
- Core services remain available under their existing contracts. A plugin exports its own versioned API through `provides`. Only a direct dependency makes that API available to another plugin. Each process resolves its own plugins. Cross-machine calls continue to use the paired protocol.

## Resolve the graph

Open `viewer` and call [`plugins.resolve`](abi/viewer.md#plugin-metadata) through the [C API](abi/include/streaming_sdk.h) or a [language binding](abi/README.md). The [Rust binding](abi/bindings/rust/README.md) uses `Endpoint::call_json`. Pass each enabled plugin's ID as a map key. Its value contains only dependency metadata. Omit the binding's `id`, `contract` and `name` fields from that value.

This request checks the optional dependency above.

```json
{
  "plugins": {
    "core.video-draw.assist": {
      "source": "https://github.com/Example/ViewingAid",
      "version": "1.0.0",
      "optionalDependencies": {"https://github.com/Example/Tools/blob/main/zoom/plugin.json": "^2"},
      "claims": {"picture.view": "exclusive"},
      "yieldTo": {"picture.view": "https://github.com/Example/Tools/blob/main/zoom/plugin.json"}
    },
    "zoom": {
      "source": "https://github.com/Example/Tools/blob/main/zoom/plugin.json",
      "version": "2.1.0",
      "claims": {"picture.view": "exclusive"}
    }
  },
  "query": ["core.video-draw.assist", "zoom"]
}
```

The result has `depends` set to true. The plan puts `zoom` first and assigns it `picture.view`. With only the assist plugin enabled, it keeps the claim. The resolver performs no network requests and grants no permissions.

## Tsuki

Use the fields above at the top level of a player binding. When any claimant uses an explicit claim map or dependency declarations, stacking requires agreement from every claimant and a contract that permits it. Older bindings can continue to use claim lists and versioned `supports` entries together. A legacy declaration cannot override an explicit exclusive claim.

See the [stackable effects](client/examples/graph/video-draw.vignette.json), [VRR policy](client/examples/graph/video-pacing.json) and [frame repair](client/examples/graph/video-repair.json). The stock policy owns only `video-pacing`. A wrapper such as [Cushion](client/examples/graph/video-pacing.cushion.json) needs a build where the policy also explicitly opts into stacking. The default installation keeps the VRR deadline exclusive.

For a loader that implements [plugin_api.h](client/include/plugin_api.h), a provider can declare `"provides": {"timing": "2.1.0"}` and export `m7_get_api_v1`. A consumer can export `m7_bind_apis_v1` to receive Core and its direct imports before open. Check the table's major version and size. API functions must work independently of session startup. Copy borrowed strings or callback pointers during binding. A shared library can serve several contracts. Keep state per contract and account for concurrent calls.

The [player’s native loader](plugins/src/native/apis.rs) validates the declared exports and binds direct imports. Tables remain valid through the consumer’s close. An absent optional dependency contributes no imports. The common API’s [`native.find_api`](abi/native.md#lookup-helpers) checks a caller-supplied import array. Embedders can also supply [linked providers and decorators](plugins/README.md#let-plugins-call-or-replace-an-existing-implementation).

On Linux and Windows, stock player policies share an embedded SDK User worker by default. That worker cannot import native API tables or load an arbitrary library. To test a trusted native replacement, set `M7_CORE_SANDBOX=off` for that player invocation. Native code runs with full client access. This setting leaves locally imported Linux filters isolated.

The generic continuation in [support_provider.h](client/include/support_provider.h) belongs to the operation being stacked. Check the next provider's ID before relying on a specific implementation. Input mappers can return `M7_DESKTOP_DEFAULT` to continue. Native plugins are trusted in-process code. These checks govern the SDK's dispatch and imports.

Use `plugins lock` on the assembled player package to print pins for bindings with a source URL. Each pin records the source, version, full commit and artifact SHA-256. Pass `plugins lock COMMIT` to supply one revision for bindings without their own commit, provided those bindings come from one repository. Review the JSON before installing it as `core-plugins/plugins.lock.json` beside the player. The [loader](plugins/src/plugins/packaged/lock.rs) compares the installed package with this optional lock offline.

For a custom loader, call `plugins.pin` on the [`viewer` endpoint](abi/viewer.md#plugin-metadata) to validate the metadata for one pin. The application must independently verify the artifact and enforce its release set. An externally supplied revision is an operator assertion.

The signed data library also accepts dependency URLs. It keeps its fixed operation contracts and cannot load native code. For GitHub releases, publish the signed index as `index.json`, with `<sha256>.m7` and `<sha256>.sig` alongside it. The plugin manager can preview the release source for a missing requirement. The manager can also review a signed collection ZIP up to 4 MiB. Use `plugins manage preview INPUT CHANNEL` with an absolute ZIP path and `zip`, or a public GitHub repository URL and `stable` or `prerelease`. After verifying the publisher’s fingerprint independently, pass the same input and channel, the returned review pin and the selected ID to `plugins manage install-release INPUT CHANNEL PIN ID`. A changed release requires another review.

## Amaterasu

For the signed interface worker path, put the declaration in the `plugin` member of the worker manifest **before signing**. Use fully qualified operation names. A provider can let layers participate in one method while reserving another.

```json
{
  "version": 1,
  "drivers": [],
  "plugin": {
    "source": "https://github.com/Example/Display",
    "version": "3.2.0",
    "provides": { "example.display": "1.0.0" },
    "claims": {
      "example.display.resize": "stackable",
      "example.display.destroy": "exclusive"
    }
  }
}
```

The announced interface and operations must agree with the signed declaration. A layer declares each operation configured for it. The operator still grants access and chooses the layer order. For a new API, a caller needs both a compatible direct dependency and an operator grant for each method it calls. Worker declarations can only narrow those grants. An optional layer may release an operation via `yieldTo`. An interface provider must retain its base implementation. Existing all-legacy sessions keep their existing rules.

Run `vibeshine-module-state lock-interfaces SESSION.json` to print pins for versioned providers and layers. Add the resulting object as `lock` in the operator's session file. A pin covers the full signed artifact, including the embedded declaration. The command requires a commit on each participating worker. It does not start workers or include one-shot consumers.

## Distribution

For built-in module updates, a GitHub repository or binding URL in the operator's module configuration selects the repository's latest release assets (`latest.json` and the signed manifest's digest filename). Existing publisher pins and rollback checks still apply.
