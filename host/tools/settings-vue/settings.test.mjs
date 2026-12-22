import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { compileSettingsVue } from "./index.mjs";

const field = '<SettingsField v-model="settings.card" />';
const sfc = (body) => `<template>\n  ${body}\n</template>`;
const compile = (source, keys = ["card"]) => compileSettingsVue(source, { keys });

test("emits groups, plain text and bindings in visual order", () => {
  const source = `
    <!-- Display assignment -->
    <template>
      <SettingsSection title="Display &amp; video">
        <SettingsText>Use &lt;auto&gt; to select the card.</SettingsText>
        ${field}
        <SettingsSection>
          <SettingsField v-model="settings.connector"></SettingsField>
        </SettingsSection>
      </SettingsSection>
    </template>`;
  assert.deepEqual(compile(source, ["card", "connector"]), [{
    kind: "group",
    title: "Display & video",
    children: [
      { kind: "text", text: "Use <auto> to select the card." },
      { kind: "field", key: "card" },
      { kind: "group", children: [{ kind: "field", key: "connector" }] },
    ],
  }]);
});

test("requires every declared key exactly once", () => {
  assert.throws(() => compile(sfc(field), ["card", "connector"]), /Missing SettingsField for connector/);
  assert.throws(() => compile(sfc(field + field)), /already bound/);
  assert.throws(() => compile(sfc(field), ["connector"]), /undeclared/);
  assert.throws(() => compile(sfc(field), ["card", "card"]), /must be unique/);
  for (const key of ["a\n", "_card", "__proto__", "constructor", "prototype", "capsLock", "k".repeat(65)]) {
    assert.throws(() => compile(sfc(field), [key]), /Invalid declared setting key/);
  }
});

test("rejects executable and unsupported Vue and HTML syntax", () => {
  const unsupported = [
    sfc(field) + "<script></script>",
    sfc(field) + "<script setup>doSomething()</script>",
    sfc(field) + "<style/>",
    sfc(field) + "<config/>",
    sfc(field) + "<template/>",
    "unparsed text" + sfc(field),
    "<!DOCTYPE html>" + sfc(field),
    `<template src="other.vue">${field}</template>`,
    `<template v-pre><SettingsText>Static</SettingsText>${field}</template>`,
    sfc(`<SettingsText>{{ evaluate() }}</SettingsText>${field}`),
    sfc(`<SettingsText>Hidden <!DOCTYPE html> markup</SettingsText>${field}`),
    sfc(`<SettingsText v-pre>{{ evaluate() }}</SettingsText>${field}`),
    sfc(`<SettingsText :text="evaluate()" />${field}`),
    sfc(`<SettingsText><em>Text</em></SettingsText>${field}`),
    sfc(`<SettingsSection :title="evaluate()">${field}</SettingsSection>`),
    sfc(`<SettingsSection title="Display" v-pre>${field}</SettingsSection>`),
    sfc(`<SettingsSection class="plugin">${field}</SettingsSection>`),
    sfc(`<SettingsSection title="One" title="Two">${field}</SettingsSection>`),
    sfc(`<SettingsSection>${field}`),
    sfc('<SettingsField v-model="settings.card" @change="evaluate()" />'),
    sfc('<SettingsField v-model="settings.card" v-if="visible" />'),
    sfc('<SettingsField v-model.trim="settings.card" />'),
    sfc('<SettingsField v-model:[property]="settings.card" />'),
    sfc('<SettingsField v-model="settings.card = evaluate()" />'),
    sfc('<SettingsField v-model="settings.card.other" />'),
    sfc('<SettingsField v-model="settings[\'card\']" />'),
    sfc('<SettingsField v-model="settings.card">unexpected</SettingsField>'),
    sfc(`<input v-model="settings.card" />${field}`),
    sfc(`<component is="SettingsField" v-model="settings.card" />${field}`),
  ];
  for (const source of unsupported) {
    assert.throws(() => compile(source), /Settings\.vue:\d+:\d+:/, source);
  }
});

test("enforces layout bounds using Unicode scalar counts", () => {
  const emoji = "🎮".repeat(128);
  assert.equal(compile(sfc(`<SettingsSection title="${emoji}">${field}</SettingsSection>`))[0].title, emoji);
  assert.throws(() => compile(sfc(`<SettingsSection title="${emoji}a">${field}</SettingsSection>`)),
    /1 to 128 characters/);
  assert.throws(() => compile(sfc(`<SettingsText>${"x".repeat(1025)}</SettingsText>${field}`)),
    /1 to 1024 characters/);
  assert.throws(() => compile(sfc(`<SettingsText>&#x7f;</SettingsText>${field}`)),
    /literal text/);
  assert.throws(() => compile(sfc(`<SettingsSection/>${field}`)),
    /requires at least one/);
  assert.throws(() => compile(sfc("<SettingsSection>".repeat(8) + field + "</SettingsSection>".repeat(8))),
    /up to 8 component levels/);
  assert.throws(() => compile(sfc("<SettingsText>text</SettingsText>".repeat(128) + field)),
    /up to 128 components/);
  const largeText = "<SettingsText>" + "🎮".repeat(1024) + "</SettingsText>";
  assert.throws(() => compile(sfc(largeText.repeat(17) + field)), /64 KiB/);
});

test("CLI keeps the existing layout when compilation fails", async () => {
  const directory = await mkdtemp(join(tmpdir(), "settings-vue-"));
  const input = join(directory, "Settings.vue");
  const output = join(directory, "layout.json");
  const cli = fileURLToPath(new URL("./cli.mjs", import.meta.url));
  const run = () => spawnSync(process.execPath, [cli, input, output, "card"], { encoding: "utf8" });
  try {
    await writeFile(input, sfc(field));
    await writeFile(output, "previous", { mode: 0o640 });
    const result = run();
    assert.equal(result.status, 0, result.stderr);
    const before = await readFile(output, "utf8");
    assert.deepEqual(JSON.parse(before), [{ kind: "field", key: "card" }]);
    assert.equal((await stat(output)).mode & 0o777, 0o640);

    await writeFile(input, sfc(field + field));
    const invalid = run();
    assert.equal(invalid.status, 1, invalid.stderr);
    assert.match(invalid.stderr, /Settings\.vue:2:\d+: .*already bound/);
    assert.equal(await readFile(output, "utf8"), before);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});
