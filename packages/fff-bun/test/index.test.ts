import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { findBinary } from "../src/download";
import { FileFinder } from "../src/index";
import { createLibraryPathResolver, shouldUseEmbeddedLibrary } from "../src/library-path";
import {
  getLibExtension,
  getLibFilename,
  getNpmPackageName,
  getTriple,
} from "../src/platform";

// Cross-platform path normalization helpers
const normalizePath = (path: string | null | undefined): string | null => {
  if (!path) return null;
  // Convert backslashes to forward slashes for consistent comparison
  return path.replace(/\\/g, "/");
};

const testDir = process.cwd();

function withProcessPlatform<T>(platform: string, arch: string, fn: () => T): T {
  const platformDescriptor = Object.getOwnPropertyDescriptor(process, "platform");
  const archDescriptor = Object.getOwnPropertyDescriptor(process, "arch");

  Object.defineProperty(process, "platform", { value: platform, configurable: true });
  Object.defineProperty(process, "arch", { value: arch, configurable: true });

  try {
    return fn();
  } finally {
    if (platformDescriptor) {
      Object.defineProperty(process, "platform", platformDescriptor);
    }
    if (archDescriptor) {
      Object.defineProperty(process, "arch", archDescriptor);
    }
  }
}

describe("Platform Detection", () => {
  test("getTriple returns valid triple", () => {
    const triple = getTriple();
    expect(triple).toMatch(
      /^(x86_64|aarch64|arm)-(apple-darwin|unknown-linux-(gnu|musl)|pc-windows-msvc|unknown-freebsd)$/,
    );
  });

  test("getTriple supports FreeBSD", () => {
    expect(withProcessPlatform("freebsd", "x64", () => getTriple())).toBe(
      "x86_64-unknown-freebsd",
    );
    expect(withProcessPlatform("freebsd", "arm64", () => getTriple())).toBe(
      "aarch64-unknown-freebsd",
    );
  });

  test("getNpmPackageName maps FreeBSD architectures to platform packages", () => {
    expect(withProcessPlatform("freebsd", "x64", () => getNpmPackageName())).toBe(
      "@ff-labs/fff-bin-freebsd-x64",
    );
    expect(withProcessPlatform("freebsd", "arm64", () => getNpmPackageName())).toBe(
      "@ff-labs/fff-bin-freebsd-arm64",
    );
  });

  test("getLibExtension returns correct extension", () => {
    const ext = getLibExtension();
    const platform = process.platform;

    if (platform === "darwin") {
      expect(ext).toBe("dylib");
    } else if (platform === "win32") {
      expect(ext).toBe("dll");
    } else {
      expect(ext).toBe("so");
    }
  });

  test("getLibFilename returns correct filename", () => {
    const filename = getLibFilename();
    const ext = getLibExtension();

    if (process.platform === "win32") {
      expect(filename).toBe(`fff_c.${ext}`);
    } else {
      expect(filename).toBe(`libfff_c.${ext}`);
    }
  });
});

describe("Embedded Library Selection", () => {
  const embeddedPath = "/$bunfs/root/libfff_c.so";
  const customPath = "/usr/local/lib/libfff_c.so";

  test("FreeBSD compiled binaries prefer FFF_C_LIB over the embedded library", () => {
    expect(shouldUseEmbeddedLibrary(embeddedPath, "freebsd", customPath)).toBe(false);
  });

  test("FreeBSD compiled binaries use the embedded library without FFF_C_LIB", () => {
    expect(shouldUseEmbeddedLibrary(embeddedPath, "freebsd", undefined)).toBe(true);
    expect(shouldUseEmbeddedLibrary(embeddedPath, "freebsd", "")).toBe(true);
  });

  test("other platforms keep embedded library precedence over FFF_C_LIB", () => {
    for (const platform of ["darwin", "linux", "win32"]) {
      expect(shouldUseEmbeddedLibrary(embeddedPath, platform, customPath)).toBe(true);
    }
  });

  test("non-embedded paths never select the embedded library", () => {
    expect(shouldUseEmbeddedLibrary(null, "freebsd", undefined)).toBe(false);
    expect(
      shouldUseEmbeddedLibrary("/project/node_modules/libfff_c.so", "freebsd", undefined),
    ).toBe(false);
    expect(
      shouldUseEmbeddedLibrary(
        "/project/node_modules/libfff_c.so",
        "freebsd",
        customPath,
      ),
    ).toBe(false);
  });

  test("library path is resolved once and reused for both loaders", () => {
    let calls = 0;
    const resolveLibraryPath = createLibraryPathResolver(() => {
      calls += 1;
      return `/lib/${calls}/libfff_c.so`;
    });

    expect(resolveLibraryPath()).toBe("/lib/1/libfff_c.so");
    expect(resolveLibraryPath()).toBe("/lib/1/libfff_c.so");
    expect(calls).toBe(1);
  });
});

describe("Binary Detection", () => {
  test("findBinary returns a path", () => {
    const path = findBinary();
    expect(path).not.toBeNull();
  });
});

describe("FileFinder - Health Check", () => {
  test("healthCheckStatic works without an instance", () => {
    const result = FileFinder.healthCheckStatic();
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(result.value.version).toBeDefined();
      expect(result.value.git.available).toBe(true);
      expect(result.value.filePicker.initialized).toBe(false);
    }
  });
});

test("create passes extraIgnore rules to the native finder", () => {
  const basePath = fs.mkdtempSync(path.join(os.tmpdir(), "fff-bun-extra-ignore-"));
  let finder: FileFinder | undefined;
  try {
    fs.writeFileSync(path.join(basePath, "keep.txt"), "keep");
    fs.writeFileSync(path.join(basePath, "drop.txt"), "drop");
    const created = FileFinder.create({ basePath, extraIgnore: ["/drop.txt"] });
    if (!created.ok) throw new Error(created.error);
    finder = created.value;
    expect(finder.waitForScanBlocking(10_000)).toEqual({ ok: true, value: true });
    const files = finder.glob("**/*.txt");
    if (!files.ok) throw new Error(files.error);
    expect(files.value.items.map((item) => item.relativePath)).toEqual(["keep.txt"]);
  } finally {
    finder?.destroy();
    fs.rmSync(basePath, { recursive: true, force: true });
  }
});

test("Git and .ignore rules can be disabled independently", () => {
  const basePath = fs.mkdtempSync(path.join(os.tmpdir(), "fff-bun-ignore-controls-"));
  try {
    execFileSync("git", ["init", "-q", basePath]);
    fs.writeFileSync(path.join(basePath, ".gitignore"), "git.txt\n");
    fs.writeFileSync(path.join(basePath, ".ignore"), "ignore.txt\n");
    for (const name of ["git.txt", "ignore.txt", "extra.txt", "keep.txt"]) {
      fs.writeFileSync(path.join(basePath, name), "");
    }

    for (const [disableGit, disableIgnoreFiles, expected] of [
      [false, false, ["keep.txt"]],
      [true, false, ["git.txt", "keep.txt"]],
      [false, true, ["ignore.txt", "keep.txt"]],
      [true, true, ["git.txt", "ignore.txt", "keep.txt"]],
    ] as const) {
      const created = FileFinder.create({
        basePath,
        disableGit,
        disableIgnoreFiles,
        disableWatch: true,
        extraIgnore: ["/extra.txt"],
      });
      if (!created.ok) throw new Error(created.error);
      try {
        expect(created.value.waitForScanBlocking(10_000)).toEqual({
          ok: true,
          value: true,
        });
        const files = created.value.glob("**/*.txt");
        if (!files.ok) throw new Error(files.error);
        expect(files.value.items.map((item) => item.relativePath).sort()).toEqual([
          ...expected,
        ]);
      } finally {
        created.value.destroy();
      }
    }
  } finally {
    fs.rmSync(basePath, { recursive: true, force: true });
  }
});

describe("FileFinder - Full Lifecycle", () => {
  let finder: FileFinder;

  beforeAll(() => {
    const result = FileFinder.create({ basePath: testDir });
    expect(result.ok).toBe(true);
    if (result.ok) {
      finder = result.value;
    }
  });

  afterAll(() => {
    finder?.destroy();
  });

  test("create succeeds with valid path", () => {
    expect(finder).toBeDefined();
    expect(finder.isDestroyed).toBe(false);
  });

  test("isScanning returns a boolean", () => {
    const scanning = finder.isScanning();
    expect(typeof scanning).toBe("boolean");
  });

  test("getScanProgress returns valid data", () => {
    const result = finder.getScanProgress();
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(typeof result.value.scannedFilesCount).toBe("number");
      expect(typeof result.value.isScanning).toBe("boolean");
    }
  });

  test("waitForScanBlocking completes", () => {
    // Small timeout - scan should be fast or already done
    const result = finder.waitForScanBlocking(500);
    expect(result.ok).toBe(true);
  });

  test("search with empty query returns all files", () => {
    // First check scan progress to see if files were indexed
    const progress = finder.getScanProgress();
    if (progress.ok) {
    }

    const result = finder.fileSearch("");
    expect(result.ok).toBe(true);

    if (result.ok) {
      if (result.value.items.length > 0) {
        // Log first few paths to see format on Windows
        // Items are strings (file paths), not objects
        const _samplePaths = result.value.items
          .slice(0, 3)
          .map((item) =>
            normalizePath(typeof item === "string" ? item : item.relativePath),
          );
      }
      // Empty query should return files (frecency-sorted)
      expect(result.value.totalFiles).toBeGreaterThan(0);
    } else {
    }
  });

  test("search returns a valid result structure", () => {
    const result = finder.fileSearch("Cargo.toml");
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(typeof result.value.totalMatched).toBe("number");
      expect(typeof result.value.totalFiles).toBe("number");
      expect(Array.isArray(result.value.items)).toBe(true);
      expect(Array.isArray(result.value.scores)).toBe(true);
    }
  });

  test("exact filename query decodes exactMatch=true (#888)", () => {
    const result = finder.fileSearch("package.json", { pageSize: 5 });
    expect(result.ok).toBe(true);
    if (result.ok) {
      const idx = result.value.items.findIndex((i) => i.relativePath === "package.json");
      expect(idx).toBeGreaterThanOrEqual(0);
      const score = result.value.scores[idx];
      expect(score.matchType).toBe("exact_filename");
      expect(score.exactMatch).toBe(true);
      expect(typeof score.pathAlignmentBonus).toBe("number");
    }
  });

  test("search returns empty for non-matching query", () => {
    const result = finder.fileSearch("xyznonexistentfilenamexyz123456");
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(result.value.totalMatched).toBe(0);
      expect(result.value.items.length).toBe(0);
    }
  });

  test("search respects pageSize option", () => {
    const result = finder.fileSearch("ts", { pageSize: 3 });
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(result.value.items.length).toBeLessThanOrEqual(3);
    }
  });

  test("glob filters by extension via raw pattern", () => {
    const result = finder.glob("**/*.ts", { pageSize: 50 });
    expect(result.ok).toBe(true);
    if (result.ok) {
      expect(result.value.items.length).toBeGreaterThan(0);
      for (const item of result.value.items) {
        expect(item.relativePath.endsWith(".ts")).toBe(true);
      }
    }
  });

  test("glob returns empty result for non-matching pattern", () => {
    const result = finder.glob("**/this-extension-does-not-exist-anywhere.zzz");
    expect(result.ok).toBe(true);
    if (result.ok) {
      expect(result.value.items.length).toBe(0);
    }
  });

  test("glob rejects empty pattern", () => {
    const result = finder.glob("");
    expect(result.ok).toBe(false);
  });

  test("glob respects pageSize", () => {
    const result = finder.glob("**/*.ts", { pageSize: 2 });
    expect(result.ok).toBe(true);
    if (result.ok) {
      expect(result.value.items.length).toBeLessThanOrEqual(2);
    }
  });

  test("glob pageIndex offsets results", () => {
    // pageIndex is a raw item offset (not a page-count multiplier). Verify
    // by skipping the first item and checking the second result begins
    // where page0[1] left off.
    const page0 = finder.glob("**/*.ts", { pageSize: 5, pageIndex: 0 });
    const page1 = finder.glob("**/*.ts", { pageSize: 5, pageIndex: 1 });
    expect(page0.ok).toBe(true);
    expect(page1.ok).toBe(true);
    if (
      page0.ok &&
      page1.ok &&
      page0.value.items.length > 1 &&
      page1.value.items.length > 0
    ) {
      expect(page1.value.items[0]!.relativePath).toBe(page0.value.items[1]!.relativePath);
    }
  });

  test("glob directory-prefix pattern matches only that subtree", () => {
    const result = finder.glob("src/**/*.ts", { pageSize: 100 });
    expect(result.ok).toBe(true);
    if (result.ok) {
      for (const item of result.value.items) {
        expect(item.relativePath.startsWith("src/")).toBe(true);
        expect(item.relativePath.endsWith(".ts")).toBe(true);
      }
    }
  });

  test("glob result items carry expected fields", () => {
    const result = finder.glob("**/*.ts", { pageSize: 1 });
    expect(result.ok).toBe(true);
    if (result.ok && result.value.items.length > 0) {
      const item = result.value.items[0];
      expect(typeof item.relativePath).toBe("string");
      expect(typeof item.fileName).toBe("string");
      expect(item.relativePath.length).toBeGreaterThan(0);
    }
  });

  test("glob literal extension pattern (no leading **) still filters", () => {
    const result = finder.glob("*.ts", { pageSize: 100 });
    expect(result.ok).toBe(true);
    // Don't assert non-zero — depends on whether top-level .ts files exist.
    // Just assert all returned items match.
    if (result.ok) {
      for (const item of result.value.items) {
        expect(item.relativePath.endsWith(".ts")).toBe(true);
      }
    }
  });

  test("grep plain text returns matching lines", () => {
    const result = finder.grep("fff-core", {
      mode: "plain",
    });
    expect(result.ok).toBe(true);

    if (result.ok) {
      if (result.value.items.length > 0) {
        // Log sample match to verify content on Windows
        const first = result.value.items[0];
        const _normalizedPath = normalizePath(first.relativePath);
      }

      expect(result.value.totalMatched).toBeGreaterThan(0);
      expect(result.value.items.length).toBeGreaterThan(0);

      const first = result.value.items[0];
      expect(typeof first.relativePath).toBe("string");
      // Normalize path for cross-platform validation
      const normalizedFirstPath = normalizePath(first.relativePath);
      expect(normalizedFirstPath).toBeTruthy();
      expect(typeof first.lineNumber).toBe("number");
      expect(first.lineNumber).toBeGreaterThan(0);
      expect(typeof first.lineContent).toBe("string");
      expect(first.lineContent.toLowerCase()).toContain("fff-core");
      expect(Array.isArray(first.matchRanges)).toBe(true);
      expect(first.matchRanges.length).toBeGreaterThan(0);

      expect(typeof result.value.totalFilesSearched).toBe("number");
      expect(typeof result.value.totalFiles).toBe("number");
      expect(typeof result.value.filteredFileCount).toBe("number");
    } else {
    }
  });

  test("grep respects pageSize option", () => {
    // Cap to one match per file so pageSize bounds the total deterministically.
    const unbounded = finder.grep("import", {
      mode: "plain",
      maxMatchesPerFile: 1,
    });
    expect(unbounded.ok).toBe(true);
    if (!unbounded.ok) return;
    expect(unbounded.value.items.length).toBeGreaterThan(2);

    const limited = finder.grep("import", {
      mode: "plain",
      maxMatchesPerFile: 1,
      pageSize: 2,
    });
    expect(limited.ok).toBe(true);
    if (!limited.ok) return;
    expect(limited.value.items.length).toBeLessThanOrEqual(2);
    expect(limited.value.items.length).toBeLessThan(unbounded.value.items.length);
    expect(limited.value.nextCursor).not.toBeNull();
  });

  test("grep fuzzy mode returns results with scores", () => {
    // Intentional typo: "depdnency" instead of "dependency" to exercise fuzzy matching
    const result = finder.grep("depdnency", {
      mode: "fuzzy",
    });
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(result.value.totalMatched).toBeGreaterThan(0);
      expect(result.value.items.length).toBeGreaterThan(0);

      const first = result.value.items[0];
      expect(typeof first.relativePath).toBe("string");
      // Normalize path for cross-platform validation
      const normalizedFirstPath = normalizePath(first.relativePath);
      expect(normalizedFirstPath).toBeTruthy();
      expect(typeof first.lineNumber).toBe("number");
      expect(typeof first.lineContent).toBe("string");
      // Fuzzy mode should produce a fuzzyScore on each match
      expect(typeof first.fuzzyScore).toBe("number");
    }
  });

  test("healthCheck shows initialized state", () => {
    const result = finder.healthCheck();
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(result.value.filePicker.initialized).toBe(true);
      expect(result.value.filePicker.basePath).toBeDefined();
      // Normalize basePath for cross-platform comparison
      const normalizedBasePath = normalizePath(result.value.filePicker.basePath || "");
      const normalizedTestDir = normalizePath(testDir);
      expect(normalizedBasePath).toBe(normalizedTestDir);
      expect(typeof result.value.filePicker.indexedFiles).toBe("number");
    }
  });

  test("healthCheck detects git repository", () => {
    const result = finder.healthCheck(testDir);
    expect(result.ok).toBe(true);

    if (result.ok) {
      expect(result.value.git.available).toBe(true);
      expect(typeof result.value.git.repositoryFound).toBe("boolean");
    }
  });

  test("destroy and re-create works", () => {
    finder.destroy();
    expect(finder.isDestroyed).toBe(true);

    const result = FileFinder.create({ basePath: testDir });
    expect(result.ok).toBe(true);
    if (result.ok) {
      finder = result.value;
    }
    expect(finder.isDestroyed).toBe(false);
  });

  test("multiple instances can coexist", () => {
    const result2 = FileFinder.create({ basePath: testDir });
    expect(result2.ok).toBe(true);

    if (result2.ok) {
      const finder2 = result2.value;

      // Both should work independently
      const search1 = finder.fileSearch("Cargo");
      const search2 = finder2.fileSearch("Cargo");

      expect(search1.ok).toBe(true);
      expect(search2.ok).toBe(true);

      // Destroying one should not affect the other
      finder2.destroy();

      const search3 = finder.fileSearch("Cargo");
      expect(search3.ok).toBe(true);
    }
  });
});

describe("FileFinder - Directory Search", () => {
  let finder: FileFinder;
  const tmpDir = path.join(testDir, "__test_dirs__");
  const sep = path.sep;

  beforeAll(() => {
    fs.mkdirSync(path.join(tmpDir, "alpha", "nested"), { recursive: true });
    fs.mkdirSync(path.join(tmpDir, "beta"), { recursive: true });
    fs.writeFileSync(path.join(tmpDir, "alpha", "file.txt"), "x");
    fs.writeFileSync(path.join(tmpDir, "alpha", "nested", "deep.txt"), "x");
    fs.writeFileSync(path.join(tmpDir, "beta", "file.txt"), "x");

    const result = FileFinder.create({ basePath: testDir });
    expect(result.ok).toBe(true);
    if (result.ok) {
      finder = result.value;
    }
    finder.waitForScanBlocking(5000);
  });

  afterAll(() => {
    finder?.destroy();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  });

  test("known directories are returned with correct paths", () => {
    const result = finder.directorySearch("__test_dirs__");
    expect(result.ok).toBe(true);
    if (!result.ok) return;

    const paths = result.value.items.map((i) => i.relativePath);
    expect(paths).toContain(`__test_dirs__${sep}alpha${sep}`);
    expect(paths).toContain(`__test_dirs__${sep}beta${sep}`);
    expect(paths).toContain(`__test_dirs__${sep}alpha${sep}nested${sep}`);
  });

  test("nested directory uses native separators and correct dirName", () => {
    const result = finder.directorySearch("nested");
    expect(result.ok).toBe(true);
    if (!result.ok) return;

    const nested = result.value.items.find((i) => i.relativePath.includes("nested"));
    expect(nested).toBeDefined();
    expect(nested!.relativePath).toBe(`__test_dirs__${sep}alpha${sep}nested${sep}`);
    expect(nested!.dirName).toBe(`nested${sep}`);
  });
});

describe("FileFinder - Error Handling", () => {
  test("search fails on destroyed instance", () => {
    const createResult = FileFinder.create({ basePath: testDir });
    expect(createResult.ok).toBe(true);
    if (!createResult.ok) return;

    const f = createResult.value;
    f.destroy();

    const result = f.fileSearch("test");
    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toContain("destroyed");
    }
  });

  test("getScanProgress fails on destroyed instance", () => {
    const createResult = FileFinder.create({ basePath: testDir });
    expect(createResult.ok).toBe(true);
    if (!createResult.ok) return;

    const f = createResult.value;
    f.destroy();

    const result = f.getScanProgress();
    expect(result.ok).toBe(false);
  });

  test("create fails with invalid path", () => {
    // Use a cross-platform invalid path
    const invalidPath =
      process.platform === "win32"
        ? "C:\\nonexistent\\path\\that\\does\\not\\exist"
        : "/nonexistent/path/that/does/not/exist";

    const result = FileFinder.create({
      basePath: invalidPath,
    });

    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toContain("Failed");
    }
  });
});

describe("Result Type Helpers", () => {
  test("ok helper creates success result", async () => {
    const { ok } = await import("../src/fff-api");
    const result = ok(42);
    expect(result.ok).toBe(true);
    if (result.ok) {
      expect(result.value).toBe(42);
    }
  });

  test("err helper creates error result", async () => {
    const { err } = await import("../src/fff-api");
    const result = err<number>("something went wrong");
    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toBe("something went wrong");
    }
  });
});
