#!/usr/bin/env node
import { chmod, mkdtemp, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { compileSettingsVue } from "./index.mjs";

const [source, destination, ...keys] = process.argv.slice(2);

try {
  if (!source || !destination || !keys.length) {
    throw new Error("Usage: vibeshine-settings-vue <input.vue> <layout.json> <key> [key ...]");
  }
  if (resolve(source) === resolve(destination)) {
    throw new Error("The input and output paths must differ");
  }
  const input = new TextDecoder("utf-8", { fatal: true }).decode(await readFile(source));
  const layout = compileSettingsVue(input, { keys, filename: source });

  const existing = await stat(destination).catch((error) => {
    if (error.code !== "ENOENT") throw error;
  });
  const temporaryDirectory = await mkdtemp(join(dirname(destination), ".settings-vue-"));
  const staged = join(temporaryDirectory, "layout.json");
  try {
    await writeFile(staged, `${JSON.stringify(layout, null, 2)}\n`);
    if (existing) await chmod(staged, existing.mode & 0o777);
    await rename(staged, destination);
  } finally {
    await rm(temporaryDirectory, { recursive: true, force: true });
  }
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
