import { afterAll, afterEach, beforeEach, describe, expect, test } from "bun:test";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { FileFinder } from "../src/index";

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fff-layers-"));
fs.writeFileSync(path.join(tmp, "scanned.ts"), "export {};\n");

async function open(basePath = tmp): Promise<FileFinder> {
  const created = FileFinder.create({ basePath, disableWatch: true });
  if (!created.ok) throw new Error(created.error);
  const finder = created.value;
  expect(await finder.waitForIndexReady(5000)).toEqual({ ok: true, value: true });
  return finder;
}

describe("FileFinder - index layers", () => {
  let finder: FileFinder;

  beforeEach(async () => {
    finder = await open();
  });

  afterEach(() => finder.destroy());

  afterAll(() => {
    fs.rmSync(tmp, { recursive: true, force: true });
  });

  async function saveTree(name: string, file: string) {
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

  test("mapped paths survive atomic replacement", async () => {
    const index = path.join(tmp, "mapped.fff");
    await saveTree("old.ts", index);
    const opened = FileFinder.openMapped(tmp, index);
    if (!opened.ok) throw new Error(opened.error);
    try {
      expect(opened.value.layerFileCount(0)).toEqual({ ok: true, value: 1 });
      await saveTree("new.ts", index);
      expect(opened.value.mapLayer(index)).toEqual({ ok: true, value: 2 });
      for (const name of ["old.ts", "new.ts"]) {
        const found = opened.value.fileSearch(name);
        if (!found.ok) throw new Error(found.error);
        expect(found.value.items[0]?.relativePath).toEqual(name);
      }
    } finally {
      opened.value.destroy();
    }
  });

  test("loaded layers survive base replacement and reject invalid IDs", async () => {
    const file = path.join(tmp, "other.fff");
    const base = path.join(tmp, "base.fff");
    await saveTree("other.ts", file);
    expect(finder.saveLayer(0, base).ok).toEqual(true);
    expect(finder.loadLayer(file)).toEqual({ ok: true, value: 2 });
    expect(finder.loadBase(base).ok).toEqual(true);
    expect(await finder.waitForIndexReady(5000)).toEqual({ ok: true, value: true });
    const layers = finder.listLayers();
    if (!layers.ok) throw new Error(layers.error);
    expect(layers.value.map((l) => l.id)).toEqual([1, 2]);
    expect(finder.layerFileCount(2)).toEqual({ ok: true, value: 1 });
    expect(finder.saveLayer(2, file).ok).toEqual(true);
    expect(finder.saveLayer(256, file).ok).toEqual(false);
    expect(finder.layerFileCount(-1).ok).toEqual(false);
    expect(finder.loadLayer(path.join(tmp, "missing.fff")).ok).toEqual(false);
  });
});
