# Vue settings layouts

Write a Vue single-file template to arrange the settings that your plugin declares in its SDK schema. Compile it during packaging and ship the generated JSON with the plugin. The host validates the complete schema and renders the settings with its own Vue controls.

```vue
<template>
  <SettingsSection title="Display selection">
    <SettingsText>The next session will use these values.</SettingsText>
    <SettingsField v-model="settings.card" />
    <SettingsField v-model="settings.connector" />
  </SettingsSection>
</template>
```

| Component | Accepted content |
| --- | --- |
| `SettingsSection` | An optional literal `title` and one or more settings components. Sections may nest. |
| `SettingsText` | Literal text and HTML character references. Use `&lt;` for a less-than sign. |
| `SettingsField` | One `v-model="settings.key"` and an empty body. The schema supplies the field's label, help, default, type and constraints. |

The source accepts one plain `<template>` block, comments, and the components above. Every schema field appears exactly once. The compiler rejects additional blocks, unknown attributes and components, interpolation, event handlers, dynamic expressions, and directives other than the field's static `v-model` binding.

From your plugin source directory, install the locked authoring dependencies and run the CLI. Adjust the SDK checkout path and supply your complete list of schema keys.

```sh
npm ci --prefix /path/to/vibeshine_sdk/tools/settings-vue
node /path/to/vibeshine_sdk/tools/settings-vue/cli.mjs Settings.vue layout.json card connector
```

Use the JSON array as `Schema::components` and validate the assembled schema before packaging. In a Rust plugin with the SDK's `json` feature enabled, embed the artifact from the package or deserialize it when preparing the declaration.

```rust
schema.components = serde_json::from_str(include_str!("../settings/layout.json"))?;
schema.validate()?;
```

For a Node packaging script, import `compileSettingsVue(source, { keys, filename })` from the SDK tool's `index.mjs` or from `@vibeshine/settings-vue` when installed as an npm dependency. The function returns the array of component objects and reports invalid source with its location. Run `npm test` from this tool's directory to exercise the compiler and CLI.
