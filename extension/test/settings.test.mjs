import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import "../settings.js";
import { modelView, modelsFor } from "../status.js";

const defaults = EasySettings.valid();

test("language lists match tr_core", () => {
  const rust = fs.readFileSync(new URL("../../crates/core/src/lib.rs", import.meta.url), "utf8");
  for (const name of ["SOURCES", "TARGETS"]) {
    const block = rust.match(new RegExp(`pub const ${name}: [^=]*= &\\[([\\s\\S]*?)\\];`))[1];
    const list = [...block.matchAll(/\("([^"]+)",\s*"([^"]+)"\)/g)].map((m) => [m[1], m[2]]);
    assert.ok(list.length > 10);
    assert.deepEqual(EasySettings[name], list, name);
  }
});

test("stored settings are validated field by field", () => {
  assert.deepEqual(defaults, {
    enabled: true, source: "auto", target: "zh", mode: "bilingual", asr: "2b",
    size: "medium", order: "translation", transparency: 30, position: 0,
  });
  assert.equal(EasySettings.valid({ enabled: false }).enabled, false);
  assert.equal(EasySettings.valid({ enabled: 0 }).enabled, true);
  for (const junk of [undefined, null, "x", 5, []]) assert.deepEqual(EasySettings.valid(junk), defaults);
  const bad = { source: "xx", target: "auto", mode: "both", asr: "7b", size: 3, order: "", transparency: 101, position: "10", extra: 1 };
  assert.deepEqual(EasySettings.valid(bad), defaults);
  assert.deepEqual(EasySettings.valid({ target: "ru", transparency: NaN, position: 70 }), { ...defaults, target: "ru", position: 70 });
});

const item = (id, bytes, ready = false) => ({ id, name: id, bytes, ready });
const missing = { type: "models", state: "missing", items: [item("2b", 2_313_732_064), item("mt", 1_908_528_448)] };

test("a models reply answers for exactly one asr + mode", () => {
  assert.equal(modelsFor(missing, defaults), true);
  assert.equal(modelsFor(missing, { asr: "nano", mode: "bilingual" }), false);
  assert.equal(modelsFor(missing, { asr: "2b", mode: "original" }), false);
});

test("model box: missing, downloading, every failure, ready", () => {
  const view = (extra) => modelView({ ...missing, ...extra }, defaults);
  assert.equal(view({}).title, "需要下载模型（4.22 GB）");
  assert.deepEqual(view({}).items, ["2b · 2.31 GB", "mt · 1.91 GB"]);
  assert.deepEqual([view({}).button, view({}).action], ["下载", "download"]);
  const running = view({ state: "downloading", doneBytes: 1e9, totalBytes: 4e9 });
  assert.deepEqual([running.text, running.button, running.action, running.done], ["1.00 GB / 4.00 GB", "取消", "cancel", 1e9]);
  const texts = new Set();
  for (const code of ["OFFLINE", "DISK_FULL", "CANCELLED", "CHECKSUM", "DOWNLOAD_FAILED"]) {
    const failed = view({ state: "failed", code, needBytes: 5e9, freeBytes: 2e9 });
    assert.deepEqual([failed.button, failed.action], ["重新下载", "download"]);
    texts.add(failed.text);
  }
  assert.equal(texts.size, 5);
  assert.match(view({ state: "failed", code: "DISK_FULL", needBytes: 5e9, freeBytes: 2e9 }).text, /还缺 3\.00 GB/);
  assert.equal(view({ state: "ready" }), null);
  assert.equal(modelView(null, defaults), null);
  // Another choice's reply asks for nothing, but its running download stays visible.
  const nano = { ...defaults, asr: "nano" };
  assert.equal(modelView(missing, nano), null);
  assert.equal(modelView({ ...missing, state: "downloading" }, nano).action, "cancel");
});
