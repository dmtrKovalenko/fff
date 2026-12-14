import { strict as assert } from "node:assert";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { after, afterEach, beforeEach, describe, it } from "node:test";
import { FileFinder } from "../dist/index.js";

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fff-node-layers-"));
fs.writeFileSync(path.join(tmp, "scanned.ts"), "export {};\n");

async function open(basePath = tmp) {
  const created = FileFinder.create({ basePath, disableWatch: true });
  assert.ok(created.ok, created.ok ? "" : created.error);
  assert.deepEqual(await created.value.waitForIndexReady(5000), { ok: true, value: true });
  return created.value;
}

describe("fff-node index layers", { concurrency: 1 }, () => {
  let finder;

  beforeEach(async () => {
    finder = await open();
  });

  afterEach(() => finder.destroy());

  after(() => {
    fs.rmSync(tmp, { recursive: true, force: true });
  });

  async function saveTree(name, file) {
    const root = fs.mkdtempSync(path.join(tmp, "source-"));
    fs.writeFileSync(path.join(root, name), "export {};");
    const source = await open(root);
    try {
      const saved = source.saveLayer(0, file);
      if (!saved.ok) throw new Error(saved.error);
    } finally {
      source.destroy();
      fs.rmSync(root, { recursive: true, force: true });
    }
  }

  it("mapped paths survive atomic replacement", async () => {
    const index = path.join(tmp, "mapped.fff");
    await saveTree("old.ts", index);
    const opened = FileFinder.openMapped(tmp, index);
    if (!opened.ok) throw new Error(opened.error);
    try {
      assert.deepEqual(opened.value.layerFileCount(0), { ok: true, value: 1 });
      await saveTree("new.ts", index);
      assert.deepEqual(opened.value.mapLayer(index), { ok: true, value: 2 });
      for (const name of ["old.ts", "new.ts"]) {
        const found = opened.value.fileSearch(name);
        if (!found.ok) throw new Error(found.error);
        assert.deepEqual(found.value.items[0]?.relativePath, name);
      }
    } finally {
      opened.value.destroy();
    }
  });

  it("loaded layers survive base replacement and reject invalid IDs", async () => {
    const file = path.join(tmp, "other.fff");
    const base = path.join(tmp, "base.fff");
    await saveTree("other.ts", file);
    assert.deepEqual(finder.saveLayer(0, base).ok, true);
    assert.deepEqual(finder.loadLayer(file), { ok: true, value: 2 });
    assert.deepEqual(finder.loadBase(base).ok, true);
    assert.deepEqual(await finder.waitForIndexReady(5000), { ok: true, value: true });
    const layers = finder.listLayers();
    if (!layers.ok) throw new Error(layers.error);
    assert.deepEqual(layers.value.map((l) => l.id), [1, 2]);
    assert.deepEqual(finder.layerFileCount(2), { ok: true, value: 1 });
    assert.deepEqual(finder.saveLayer(2, file).ok, true);
    assert.deepEqual(finder.saveLayer(256, file).ok, false);
    assert.deepEqual(finder.layerFileCount(-1).ok, false);
    assert.deepEqual(finder.loadLayer(path.join(tmp, "missing.fff")).ok, false);
  });
});
