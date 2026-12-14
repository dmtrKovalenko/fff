#!/usr/bin/env bun
import { performance } from "node:perf_hooks";
import {
  mkdirSync,
  mkdtempSync,
  rmSync,
  statSync,
  writeFileSync,
  readFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { FileFinder, type Result } from "../src/index";

const fileCount = Number(process.argv[2] ?? 100_000);
const iterations = Number(process.argv[3] ?? 5);
if (![fileCount, iterations].every((n) => Number.isSafeInteger(n) && n > 0)) {
  throw new Error("file_count and iterations must be positive integers");
}
const work = mkdtempSync(join(tmpdir(), "fff-layer-bench-"));
const queries = ["handler", "pkg7 service", "idx99"];

const paths = syntheticPaths(fileCount);
function checked<T>(result: Result<T>): T {
  if (!result.ok) throw new Error(result.error);
  return result.value;
}
console.log(`files:      ${fileCount}`);
console.log(`iterations: ${iterations}`);
console.log();

async function bench(
  name: string,
  fn: () => void,
  setup?: () => Promise<void>,
): Promise<number> {
  const times: number[] = [];
  for (let i = 0; i < iterations; i++) {
    await setup?.();
    const t0 = performance.now();
    fn();
    times.push(performance.now() - t0);
  }
  times.sort((a, b) => a - b);
  const best = times[0]!;
  const median = times[Math.floor(times.length / 2)]!;
  console.log(`${name.padEnd(46)} best ${fmt(best)}  median ${fmt(median)}`);
  return best;
}

function heap(label: string): void {
  Bun.gc(true);
  const mb = (process.memoryUsage().rss / 1024 / 1024).toFixed(1);
  console.log(`${label.padEnd(46)} rss ${mb} MB`);
}

// --- fff over FFI --------------------------------------------------------

// A fresh instance per iteration starts every run with free layer ids.
let fff = await openFinder();
const fresh = async () => {
  fff.destroy();
  fff = await openFinder();
};

heap("baseline rss");
console.log("\n== fff (FFI) ==");

const layerFile = join(work, "layer.fff");
const source = join(work, "source");
for (const path of paths) {
  const file = join(source, path);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, "");
}
const scan = await openFinder(source);
checked(scan.saveLayer(0, layerFile));
scan.destroy();
console.log(`${"layer file size".padEnd(46)} ${fmtBytes(statSync(layerFile).size)}`);
await bench(
  "loadLayer into empty instance",
  () => checked(fff.loadLayer(layerFile)),
  fresh,
);
const indexed = async () => {
  await fresh();
  checked(fff.loadLayer(layerFile));
};
await bench(
  `loadLayer with all ${fileCount} already indexed (dedup)`,
  () => checked(fff.loadLayer(layerFile)),
  indexed,
);
await fresh();
const loaded = checked(fff.loadLayer(layerFile));
await bench(`saveLayer (${fileCount})`, () => {
  checked(fff.saveLayer(loaded, join(work, "resave.fff")));
});

heap("rss with layers");
const total = checked(fff.listLayers()).reduce((n, l) => n + l.liveFileCount, 0);
console.log(`${"live files across layers".padEnd(46)} ${total}`);

for (const query of queries) {
  await bench(`fileSearch "${query}"`, () => {
    checked(fff.fileSearch(query, { pageSize: 50 }));
  });
}

fff.destroy();

// --- naive JS index ------------------------------------------------------

console.log("\n== naive JS (array + Set, JSON on disk) ==");
heap("rss before js index");

let jsIndex = paths;
const jsonFile = join(work, "index.json");
await bench("JSON.stringify + write", () => {
  writeFileSync(jsonFile, JSON.stringify(jsIndex));
});
console.log(`${"json file size".padEnd(46)} ${fmtBytes(statSync(jsonFile).size)}`);
await bench("read + JSON.parse + rebuild Set", () => {
  jsIndex = JSON.parse(readFileSync(jsonFile, "utf8"));
  if (new Set(jsIndex).size !== fileCount) throw new Error("Duplicate paths");
});
heap("rss with js index");

for (const query of queries) {
  const words = query.toLowerCase().split(" ");
  await bench(`substring filter "${query}"`, () => {
    const hits: string[] = [];
    for (const p of jsIndex) {
      const lower = p.toLowerCase();
      if (words.every((w) => lower.includes(w))) hits.push(p);
    }
  });
}

rmSync(work, { recursive: true, force: true });

// --- utilities -----------------------------------------------------------

async function openFinder(basePath = join(work, "target")): Promise<FileFinder> {
  mkdirSync(basePath, { recursive: true });
  const finder = checked(FileFinder.create({ basePath, disableWatch: true }));
  if (!checked(await finder.waitForIndexReady(5000))) {
    finder.destroy();
    throw new Error("Initial indexing timed out");
  }
  return finder;
}

function syntheticPaths(n: number): string[] {
  const dirs = ["core", "ui", "api", "util"];
  const names = ["handler", "service", "model", "view", "index"];
  const exts = ["ts", "rs", "go", "py"];
  const out: string[] = Array.from({ length: n }, () => "");
  for (let i = 0; i < n; i++) {
    out[i] =
      `packages/pkg${i % 40}/src/${dirs[i % 4]}/${names[i % 5]}_${i}.${exts[i % 4]}`;
  }
  return out;
}

function fmt(ms: number): string {
  return ms < 1
    ? `${(ms * 1000).toFixed(0).padStart(7)} µs`
    : `${ms.toFixed(2).padStart(7)} ms`;
}

function fmtBytes(n: number): string {
  return `${(n / 1024 / 1024).toFixed(2)} MB (${n} bytes)`;
}
