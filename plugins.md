# Plugin dependencies and authority

Start with the smallest operation your plugin needs to control. A pacing policy can own frame timing while the presenter submits the frame, an effect changes the pixels, and the host captures and encodes independently.

## Identify a plugin

Give each published binding a stable `source` and a semantic `version`. Use a GitHub repository URL for a single plugin or a link to a JSON binding for several plugins in one repository. The owner and repository are case insensitive. The rest of the path is case sensitive. Keep the identity stable across releases. Record the actual revision separately in `commit` as a full 40-digit Git commit ID.

A consumer uses the same URL as the key in `dependencies` or `optionalDependencies`. Values are semver requirements such as `^2.0` or `>=1.9, <2`. The requirement matches the provider's **release**. An API has its own version. For example, this Tsuki drawing plugin lets a compatible optional provider control the viewport while it keeps drawing its own layer.

```json
{
  "id": "core.video-draw.assist",
  "contract": "video-draw/1",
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

## Tsuki

Native package bindings use these fields at the top level. See the [stackable effects](client/examples/draw/video-draw.vignette.json), [VRR policy](modules/client/core-vrr/video-pacing.json) and [frame repair](modules/client/core-repair/video-repair.json). The stock policy owns only `video-pacing`. A wrapper such as [Cushion](client/examples/pacing/video-pacing.cushion.json) needs a build where the policy also explicitly opts into stacking. The default installation keeps the VRR deadline exclusive.

For a public API, add a field such as `"provides": {"timing": "2.1.0"}` and export `m7_get_api_v1`. A media or pacing consumer exports `m7_bind_apis_v1` to receive Core and its direct imports before open. Use [plugin_api.h](client/include/plugin_api.h) to check the table's major version and size. API functions must work independently of session startup. Copy borrowed strings or callback pointers during binding. A shared library can serve several contracts. Keep state per contract and account for concurrent calls.

The generic continuation in [support_provider.h](client/include/support_provider.h) belongs to the operation being stacked. Check the next provider's ID before relying on a specific implementation. Input mappers can return `M7_DESKTOP_DEFAULT` to continue. Native plugins are trusted in-process code. These checks govern the SDK's dispatch and imports.

Use `plugins lock [COMMIT]` to print the release pins of URL-addressable bindings. The optional commit covers unstamped bindings built from one repository. Review the result and install it as `core-plugins/plugins.lock.json` beside the backend. The loader checks the set of IDs, sources, versions, declared revisions and artifact hashes. An externally supplied revision is an operator assertion. Regenerate the lock when updating a pinned build.

The signed data library also accepts dependency URLs. It keeps its fixed operation contracts and cannot load native code. For GitHub releases, publish the signed index as `index.json`, with `<sha256>.m7` and `<sha256>.sig` alongside it. The plugin manager can preview the release source for a missing requirement. Users still review the signing key and choose what to install.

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

The Rust modules are `tsuki_sdk::plugins` and `vibeshine_sdk::plugins` (feature `interfaces`). Use `Plan::resolve` on enabled declarations to validate the graph and inspect direct imports, claimants and effective order. No network access occurs during dependency resolution. A source URL alone gives no publisher trust or installation permission. For built-in module updates, a GitHub repository or binding URL in the operator's module configuration selects the repository's latest release assets (`latest.json` and the signed manifest's digest filename). Existing publisher pins and rollback checks still apply.
