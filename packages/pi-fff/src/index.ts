/**
 * pi-fff: FFF-powered file search extension for pi
 *
 * Overrides built-in `find` and `grep` tools with FFF and adds FFF-backed
 * @-mention autocomplete suggestions to the interactive editor.
 */

import type {
  ExtensionAPI,
  ExtensionContext,
  ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import {
  type AutocompleteItem,
  type AutocompleteProvider,
  type Component,
  sliceByColumn,
  Text,
  visibleWidth,
} from "@earendil-works/pi-tui";
import type {
  FileFinderApi,
  GrepCursor,
  GrepMode,
  GrepResult,
  MixedItem,
  SearchResult,
} from "@ff-labs/fff-node";
import { Type, type TSchema } from "@sinclair/typebox";
import { AuxFinderPool, routePathConstraint } from "./aux-finders";
import { type FffMode, loadConfig, VALID_MODES } from "./config";
import { FilePickerFactory } from "./file-picker";
import { isFsRoot, isGitRepo, isHomeDir, resolveDbPaths } from "./paths";
import { buildQuery } from "./query";

export { SCAN_TIMEOUT_MS } from "./sdk";

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const DEFAULT_GREP_LIMIT = 20;
const DEFAULT_FIND_LIMIT = 30;
const GREP_PAGE_SIZE_MAX = 50;
// Per-file match cap. Must stay decoupled from pageSize: grep cursors advance by
// file offset, so clamping this to pageSize makes same-file overflow unreachable
// on later pages (#825). Matches the engine default.
const GREP_MAX_MATCHES_PER_FILE = 200;
const GREP_CONTEXT_MAX = 20;
const GREP_MAX_LINE_LENGTH = 500;
const MENTION_MAX_RESULTS = 20;

// If we exceed 10 seconds for indexed grep - something is definitely off
const GREP_TIME_BUDGET_MS = 10_000;
const FUZZY_STAGE_BUDGET_MS = 2_000;

const HOME_SCAN_STATUS_KEY = "fff";
const HOME_SCAN_POLL_MS = 1_000;
const HOME_SCAN_DISABLE_HINT =
  'You can prevent home dir indexing with --fff-enable-home-scan=false, FFF_ENABLE_HOME_SCAN=0, or "enableHomeDirScanning": false in pi-fff.json. ' +
  'To keep indexing but silence this warning use --fff-warn-home-scan=false, FFF_WARN_HOME_SCAN=0, or "warnOnHomeDirScan": false in pi-fff.json.';

interface ToolNames {
  grep: string;
  find: string;
  multiGrep: string;
}

const FFF_TOOL_NAMES: ToolNames = {
  grep: "ffgrep",
  find: "fffind",
  multiGrep: "fff-multi-grep",
};
const OVERRIDE_TOOL_NAMES: ToolNames = {
  grep: "grep",
  find: "find",
  multiGrep: "multi_grep",
};

function resolveToolNames(mode: FffMode): ToolNames {
  return mode === "override" ? OVERRIDE_TOOL_NAMES : FFF_TOOL_NAMES;
}

function toolNameList(names: ToolNames): string[] {
  return [names.grep, names.find, names.multiGrep];
}

// ---------------------------------------------------------------------------
// Cursor store — simple bounded Map for pagination cursors
// ---------------------------------------------------------------------------

type GrepStage =
  | "normal"
  | "definitions"
  | "references"
  | "fuzzy_definitions"
  | "fuzzy_matches";

interface ToolGrepCursor {
  cursor: GrepCursor;
  finder: FileFinderApi;
  stage: GrepStage;
  foundMatches: boolean;
  mode?: GrepMode;
  query?: string;
  suggestion?: { query: string; pattern: string; mode: GrepMode };
}

const cursorCache = new Map<string, ToolGrepCursor>();
let cursorCounter = 0;

function storeCursor(cursor: ToolGrepCursor): string {
  const id = `fff_c${++cursorCounter}`;
  cursorCache.set(id, cursor);
  if (cursorCache.size > 200) {
    const first = cursorCache.keys().next().value;
    if (first) cursorCache.delete(first);
  }
  return id;
}

function getCursor(id: string): ToolGrepCursor | undefined {
  return cursorCache.get(id);
}

// Find pagination uses a page-index cursor: native `fileSearch` takes
// pageIndex/pageSize, so the cursor is just the next page index paired with
// the query+limit that produced it. Stored tokens are opaque IDs to the agent.
interface FindCursor {
  query: string;
  pattern: string;
  pageSize: number;
  nextPageIndex: number;
  auxRoot?: string;
}

const findCursorCache = new Map<string, FindCursor>();
let findCursorCounter = 0;

function storeFindCursor(cursor: FindCursor): string {
  const id = `${++findCursorCounter}`;
  findCursorCache.set(id, cursor);
  if (findCursorCache.size > 200) {
    const first = findCursorCache.keys().next().value;
    if (first) findCursorCache.delete(first);
  }
  return id;
}

function getFindCursor(id: string): FindCursor | undefined {
  return findCursorCache.get(id);
}

// ---------------------------------------------------------------------------
// Output formatting helpers
// ---------------------------------------------------------------------------

function truncateLine(line: string, max = GREP_MAX_LINE_LENGTH): string {
  const trimmed = line.trim();
  return trimmed.length <= max ? trimmed : `${trimmed.slice(0, max)}...`;
}

// Clamp caller-supplied context to a non-negative bounded integer so a large
// value cannot multiply output size past the model window.
function clampContext(context: number | undefined): number {
  if (!context || context < 0) return 0;
  return Math.min(Math.floor(context), GREP_CONTEXT_MAX);
}

const HOT_FRECENCY = 25;
const WARM_FRECENCY = 20;

// Shared annotation helper for both find-output paths and grep-output file
// headers. Returns at most ONE tag so output stays scannable. Priority:
// git-dirty (most actionable — file is changing right now) beats frecency
// (historically often-touched). Keeping one function ensures the two tools
// never drift in how they surface git/frecency signal.
export function fffFileAnnotation(item: {
  gitStatus?: string;
  totalFrecencyScore?: number;
  accessFrecencyScore?: number;
}): string {
  const git = item.gitStatus;
  if (git && git !== "clean" && git !== "unknown" && git !== "") {
    return `  [${git} in git]`;
  }

  const frecency = item.totalFrecencyScore ?? item.accessFrecencyScore ?? 0;
  if (frecency >= HOT_FRECENCY) return "  [VERY often touched file]";
  if (frecency >= WARM_FRECENCY) return "  [often touched file]";

  return "";
}

// DO NOT ATTEMPT TO RESORT OUTPUT HERE IT ONLY CONFUSES MODELS
function formatGrepOutput(result: GrepResult): string {
  if (result.items.length === 0) return "No matches found";

  // Build file-grouped output in the order files first appear in the result.
  // This preserves native frecency ordering across files without re-sorting.
  const lines: string[] = [];
  let currentFile = "";

  for (const match of result.items) {
    if (match.relativePath !== currentFile) {
      if (lines.length > 0) lines.push("");
      currentFile = match.relativePath;
      lines.push(`${currentFile}${fffFileAnnotation(match)}`);
    }

    match.contextBefore?.forEach((line: string, i: number) => {
      const lineNum = match.lineNumber - match.contextBefore!.length + i;
      lines.push(` ${lineNum}- ${truncateLine(line)}`);
    });

    lines.push(` ${match.lineNumber}: ${truncateLine(match.lineContent)}`);

    match.contextAfter?.forEach((line: string, i: number) => {
      const lineNum = match.lineNumber + 1 + i;
      lines.push(` ${lineNum}- ${truncateLine(line)}`);
    });
  }

  return lines.join("\n");
}

// Weak-match threshold is derived from the query length, matching the
// scoring formula in crates/fff-core/src/score.rs: a perfect match scores
// `len * 16`, so we treat anything below 50% of that as scattered fuzzy noise.
// When the top score is weak, trim output to a small sample instead of dumping
// the full limit worth of noise into the agent's context.
const FIND_WEAK_SAMPLE_SIZE = 5;

function weakScoreThreshold(pattern: string): number {
  const perfect = pattern.length * 12;
  return Math.floor((perfect * 50) / 100);
}

interface FormattedFind {
  output: string;
  weak: boolean;
  shownCount: number;
}

function formatFindOutput(
  result: SearchResult,
  limit: number,
  pattern: string,
): FormattedFind {
  if (result.items.length === 0) {
    return {
      output: "No files found matching pattern",
      weak: false,
      shownCount: 0,
    };
  }

  // NO CUSTOM SORTING — trust native frecency order from the engine.
  const reordered = result.items.map((item) => ({ item }));

  // Peek at the top native score to decide whether results are scattered
  // fuzzy noise (query length-scaled threshold from score.rs).
  const topScore = result.scores[0]?.total ?? 0;
  const weak = topScore < weakScoreThreshold(pattern);
  const effective = weak ? Math.min(FIND_WEAK_SAMPLE_SIZE, limit) : limit;
  const shown = reordered.slice(0, effective);

  return {
    output: shown
      .map((p) => `${p.item.relativePath}${fffFileAnnotation(p.item)}`)
      .join("\n"),
    weak,
    shownCount: shown.length,
  };
}

// ---------------------------------------------------------------------------
// Mention autocomplete helpers
// ---------------------------------------------------------------------------

function extractAtPrefix(textBeforeCursor: string): string | null {
  const match = textBeforeCursor.match(/(?:^|[ \t])(@(?:"[^"]*|[^\s]*))$/);
  return match?.[1] ?? null;
}

function buildAtCompletionValue(path: string): string {
  return path.includes(" ") ? `@"${path}"` : `@${path}`;
}

function createFffMentionProvider(
  getItems: (query: string, signal: AbortSignal) => Promise<AutocompleteItem[]>,
): AutocompleteProvider {
  return {
    async getSuggestions(lines, cursorLine, cursorCol, options) {
      const currentLine = lines[cursorLine] || "";
      const prefix = extractAtPrefix(currentLine.slice(0, cursorCol));
      if (!prefix || options.signal.aborted) return null;

      const query = prefix.startsWith('@"') ? prefix.slice(2) : prefix.slice(1);
      const items = await getItems(query, options.signal);
      return options.signal.aborted || items.length === 0 ? null : { items, prefix };
    },
    applyCompletion(_lines, cursorLine, cursorCol, item, prefix) {
      const currentLine = _lines[cursorLine] || "";
      const before = currentLine.slice(0, cursorCol - prefix.length);
      const after = currentLine.slice(cursorCol);
      const newLine = before + item.value + after;
      const newCursorCol = cursorCol - prefix.length + item.value.length;
      return {
        lines: [..._lines.slice(0, cursorLine), newLine, ..._lines.slice(cursorLine + 1)],
        cursorLine,
        cursorCol: newCursorCol,
      };
    },
  };
}

// ---------------------------------------------------------------------------
// Extension
// ---------------------------------------------------------------------------

/**
 * Registers the FFF file search tools, commands, and autocomplete provider on `pi`.
 */
export default function fffExtension(pi: ExtensionAPI) {
  let mainFinder: FileFinderApi | null = null;
  let finderCwd: string | null = null;
  // Concurrent ensureFinder() callers share the same in-flight promise so
  // FileFinder.create() (which takes native DB locks) runs at most once per
  // base path at a time — otherwise parallel tool calls would race and
  // deadlock at the native layer (issue #403).
  let finderPromise: Promise<FileFinderApi> | null = null;
  let lifecycleId = 0;
  let activeCwd = process.cwd();

  const config = loadConfig();

  // All startup options use the same flag > env > file > fallback order.
  function getConfigValue<T>(
    flagName: string,
    envName: string,
    fileValue: T | undefined,
    fallback: T,
    parse: (value: unknown) => T | undefined = (value) => value as T,
  ): T {
    const flagValue = pi.getFlag(flagName);
    if (flagValue !== undefined) {
      const value = parse(flagValue);
      if (value !== undefined) return value;
    }

    const envValue = process.env[envName];
    if (envValue !== undefined) {
      const value = parse(envValue);
      if (value !== undefined) return value;
    }

    return fileValue ?? fallback;
  }

  function parseBoolean(value: unknown): boolean | undefined {
    if (typeof value === "boolean") return value;
    if (value === "1" || value === "true") return true;
    if (value === "0" || value === "false") return false;
    return undefined;
  }

  function parseMode(value: unknown): FffMode | undefined {
    return typeof value === "string" && VALID_MODES.includes(value as FffMode)
      ? (value as FffMode)
      : undefined;
  }

  let currentMode: FffMode = "tools-and-ui";
  let toolNames = resolveToolNames(currentMode);
  let resolvedDbPaths: ReturnType<typeof resolveDbPaths>;
  let enableFsRootScanning = false;
  let enableHomeDirScanning = true;
  let warnOnHomeDirScan = true;
  let followSymlinks = true;
  let gitRepoOnly = false;

  function setMode(mode: FffMode): void {
    currentMode = mode;
    toolNames = resolveToolNames(mode);
  }

  function resolveStartupConfig(): void {
    setMode(
      getConfigValue("fff-mode", "PI_FFF_MODE", config.mode, "tools-and-ui", parseMode),
    );
    resolvedDbPaths = resolveDbPaths({
      frecency: getConfigValue(
        "fff-frecency-db",
        "FFF_FRECENCY_DB",
        config.frecencyDbPath,
        undefined,
      ),
      history: getConfigValue(
        "fff-history-db",
        "FFF_HISTORY_DB",
        config.historyDbPath,
        undefined,
      ),
    });

    // Root scanning opt-in: FFF refuses to init at / unless this is set.
    enableFsRootScanning = getConfigValue(
      "fff-enable-root-scan",
      "FFF_ENABLE_ROOT_SCAN",
      config.enableFsRootScanning,
      false,
      parseBoolean,
    );
    // Home dir scanning is on by default (launching pi from $HOME is a normal
    // flow), but configurable so users with huge $HOME trees can opt out.
    enableHomeDirScanning = getConfigValue(
      "fff-enable-home-scan",
      "FFF_ENABLE_HOME_SCAN",
      config.enableHomeDirScanning,
      true,
      parseBoolean,
    );
    warnOnHomeDirScan = getConfigValue(
      "fff-warn-home-scan",
      "FFF_WARN_HOME_SCAN",
      config.warnOnHomeDirScan,
      true,
      parseBoolean,
    );
    // On by default: worktree and stow layouts reach their files through links,
    // and an agent silently missing them is worse than the extra walk.
    followSymlinks = getConfigValue(
      "fff-follow-symlinks",
      "FFF_FOLLOW_SYMLINKS",
      config.followSymlinks,
      true,
      parseBoolean,
    );
    gitRepoOnly = getConfigValue(
      "fff-git-repo-only",
      "FFF_GIT_REPO_ONLY",
      config.gitRepoOnly,
      false,
      parseBoolean,
    );
  }

  function getMode(): FffMode {
    return currentMode;
  }

  function shouldEnableMentions(): boolean {
    return currentMode !== "tools-only";
  }

  // Set on session_start; the only handle to the UI outside an event handler.
  // setStatus is TUI/RPC-only, hence optional.
  let uiCtx: {
    ui: {
      notify: (message: string, type?: "info" | "warning" | "error") => void;
      setStatus?: (key: string, text: string | undefined) => void;
    };
  } | null = null;
  let homeScanTimer: ReturnType<typeof setInterval> | null = null;

  function warnHomeDirScan(root: string): void {
    if (!warnOnHomeDirScan) return;
    uiCtx?.ui.notify(
      `(fff): Your cwd (${root}) is too large. Indexing will take additional time and resources.\n${HOME_SCAN_DISABLE_HINT}`,
      "warning",
    );
  }

  let pickers: FilePickerFactory | null = null;
  let auxPool: AuxFinderPool | null = null;

  function initializeFinderFactories(): void {
    if (pickers) return;

    pickers = new FilePickerFactory({
      frecencyDbPath: resolvedDbPaths.frecency,
      historyDbPath: resolvedDbPaths.history,
      onDbFailure: (error) =>
        uiCtx?.ui.notify(
          `(fff): Failed to open frecency/history database (${error}). Continuing without frecency persistence.`,
          "error",
        ),
    });
    auxPool = new AuxFinderPool({
      enableFsRootScanning,
      enableHomeDirScanning,
      followSymlinks,
      onHomeDirScan: warnHomeDirScan,
      pickers,
    });
  }

  // The native layer refuses a picker rooted at $HOME / the fs root unless the
  // matching opt-in is set (crates/fff-core/src/file_picker.rs). Detect that here
  // so the opt-out reads as "search off" instead of an init failure (issue #857).
  function scanOptOutReason(cwd: string): string | null {
    if (!enableHomeDirScanning && isHomeDir(cwd))
      return `(fff): cwd is $HOME and "enableHomeDirScanning" is false, so FFF search is disabled for this session. Start pi from a project directory, or set "enableHomeDirScanning": true / --fff-enable-home-scan=true to index $HOME.`;
    if (!enableFsRootScanning && isFsRoot(cwd))
      return `(fff): cwd is the filesystem root and "enableFsRootScanning" is false, so FFF search is disabled for this session. Start pi from a project directory, or set "enableFsRootScanning": true / --fff-enable-root-scan=true to index it.`;
    if (gitRepoOnly && !isGitRepo(cwd))
      return `(fff): cwd (${cwd}) is not inside a git repository and "gitRepoOnly" is true, so FFF search is disabled for this session. Start pi from a git repository, or set "gitRepoOnly": false / --fff-git-repo-only=false to index non-git directories.`;
    return null;
  }

  // in case cwd changes we need to figure this out
  function ensureFinder(cwd: string): Promise<FileFinderApi> {
    const optOut = scanOptOutReason(cwd);
    if (optOut) return Promise.reject(new Error(optOut));

    if (mainFinder && !mainFinder.isDestroyed && finderCwd === cwd)
      return Promise.resolve(mainFinder);

    if (finderPromise) return finderPromise;

    const generation = lifecycleId;
    const pending = (async () => {
      if (mainFinder && !mainFinder.isDestroyed) {
        mainFinder.destroy();
        mainFinder = null;
        finderCwd = null;
      }

      // if the dbs can't be opened the factory falls back to a db-less picker,
      // e.g. when some other process corrupts the lock
      if (!pickers) throw new Error("FFF picker factory is not initialized");
      const created = await pickers.create({
        basePath: cwd,
        enableHomeDirScanning,
        enableFsRootScanning,
        followSymlinks,
      });
      if (generation !== lifecycleId) {
        created.destroy();
        throw new Error("FFF session ended during initialization");
      }
      mainFinder = created;
      finderCwd = cwd;
      return created;
    })().finally(() => {
      if (finderPromise === pending) finderPromise = null;
    });
    finderPromise = pending;

    return pending;
  }

  function stopHomeScanStatus(): void {
    if (homeScanTimer) {
      clearInterval(homeScanTimer);
      homeScanTimer = null;
    }
    uiCtx?.ui.setStatus?.(HOME_SCAN_STATUS_KEY, undefined);
  }

  // waitForScan() resolves on timeout too, so the scan can still be running.
  // Poll the live progress until it settles, then clear the footer.
  function trackHomeScanStatus(): void {
    stopHomeScanStatus();
    if (!uiCtx?.ui.setStatus) return;

    const tick = () => {
      const progress = mainFinder?.getScanProgress?.();
      if (!progress?.ok || !progress.value.isScanning) {
        stopHomeScanStatus();
        return;
      }
      uiCtx?.ui.setStatus?.(
        HOME_SCAN_STATUS_KEY,
        `Agent is indexing $HOME (${progress.value.scannedFilesCount} files), this can lead to high CPU`,
      );
    };

    homeScanTimer = setInterval(tick, HOME_SCAN_POLL_MS);
    // Must not hold the process open once pi is done.
    (homeScanTimer as { unref?: () => void }).unref?.();
    tick();
  }

  function destroyFinder() {
    lifecycleId++;
    finderPromise = null;
    if (mainFinder && !mainFinder.isDestroyed) {
      mainFinder.destroy();
      mainFinder = null;
      finderCwd = null;
    }

    auxPool?.destroy();
    auxPool = null;
    pickers = null;
    // UI teardown last: a throwing ctx must not leak the native finders (#948).
    stopHomeScanStatus();
  }

  async function resolveFinderForPath(
    pathParam: string | undefined,
    pattern: string,
    exclude: string | string[] | undefined,
  ): Promise<{ finder: FileFinderApi; query: string; root: string } | null> {
    const route = routePathConstraint(pathParam, activeCwd);
    if (!route) return null;
    if (!auxPool) throw new Error("FFF auxiliary finder pool is not initialized");
    // Exact root: a broader cached finder may have excluded the target subtree (#711).
    const aux = await auxPool.acquire(route.root, { exact: true });
    const query = buildQuery(route.suffix || undefined, pattern, exclude, aux.root);
    return { finder: aux.finder, query, root: aux.root };
  }

  async function getMentionItems(
    query: string,
    signal: AbortSignal,
  ): Promise<AutocompleteItem[]> {
    if (signal.aborted) return [];
    const f = await ensureFinder(activeCwd);
    if (signal.aborted) return [];

    const result = f.mixedSearch(query, { pageSize: MENTION_MAX_RESULTS });
    if (!result.ok) return [];

    return result.value.items.slice(0, MENTION_MAX_RESULTS).map((mixed: MixedItem) => {
      if (mixed.type === "directory") {
        return {
          value: buildAtCompletionValue(mixed.item.relativePath),
          label: mixed.item.dirName,
          description: mixed.item.relativePath,
        };
      }
      return {
        value: buildAtCompletionValue(mixed.item.relativePath),
        label: mixed.item.fileName,
        description: mixed.item.relativePath,
      };
    });
  }

  function registerAutocompleteProvider(ctx: {
    ui: {
      addAutocompleteProvider?: (
        factory: (current: AutocompleteProvider) => AutocompleteProvider,
      ) => void;
    };
  }) {
    // pi forks (e.g. omp) may not expose addAutocompleteProvider; skip UI wiring
    // and let tools continue to work instead of failing session_start.
    if (typeof ctx.ui.addAutocompleteProvider !== "function") return;

    ctx.ui.addAutocompleteProvider((current) => {
      const mentionProvider = createFffMentionProvider(getMentionItems);

      return {
        async getSuggestions(lines, cursorLine, cursorCol, options) {
          if (shouldEnableMentions()) {
            try {
              const mentionResult = await mentionProvider.getSuggestions(
                lines,
                cursorLine,
                cursorCol,
                options,
              );
              if (mentionResult) return mentionResult;
            } catch {
              // Delegate when FFF lookup is unavailable.
            }
          }

          return current.getSuggestions(lines, cursorLine, cursorCol, options);
        },
        applyCompletion(lines, cursorLine, cursorCol, item, prefix) {
          return current.applyCompletion(lines, cursorLine, cursorCol, item, prefix);
        },
        shouldTriggerFileCompletion(lines, cursorLine, cursorCol) {
          return (
            current.shouldTriggerFileCompletion?.(lines, cursorLine, cursorCol) ?? true
          );
        },
      };
    });
  }

  type PendingToolDefinition<
    TParams extends TSchema,
    TDetails = unknown,
    TState = any,
  > = Omit<
    ToolDefinition<TParams, TDetails, TState>,
    "name" | "label" | "promptGuidelines"
  > & {
    promptGuidelines?: (names: ToolNames) => string[];
  };

  const pendingTools: (() => string)[] = [];
  const registeredToolNames = new Set<string>();
  // A renderer is attached to a concrete registered name. Keep that name outside
  // row state so old fffgrep rows retain their title after mode changes to override.
  const renderToolNames = new WeakMap<object, string>();
  let toolsRegistered = false;

  function getRenderToolName(context: object, fallback: string): string {
    return renderToolNames.get(context) ?? fallback;
  }

  function registerTool<TParams extends TSchema, TDetails = unknown, TState = any>(
    resolveName: () => string,
    definition: PendingToolDefinition<TParams, TDetails, TState>,
  ): string {
    const resolvedName = resolveName();
    if (registeredToolNames.has(resolvedName)) return resolvedName;

    const { promptGuidelines, renderCall, ...tool } = definition;
    pi.registerTool({
      ...tool,
      name: resolvedName,
      label: resolvedName,
      promptGuidelines: promptGuidelines?.(toolNames),
      renderCall: renderCall
        ? (args, theme, context) => {
            renderToolNames.set(context, resolvedName);
            return renderCall(args, theme, context);
          }
        : undefined,
    });
    registeredToolNames.add(resolvedName);
    return resolvedName;
  }

  function queueTool<TParams extends TSchema, TDetails = unknown, TState = any>(
    resolveName: () => string,
    definition: PendingToolDefinition<TParams, TDetails, TState>,
  ): void {
    pendingTools.push(() => registerTool(resolveName, definition));

    // Pi restores historical tool rows before session_start. Register the
    // FFF-named tools now so their renderers resolve. Pi activates every
    // newly registered tool, so registerPendingTools prunes the names the
    // final mode did not select.
    registerTool(resolveName, definition);
  }

  // Pi carries the active tool list across /reload, so names activated under a
  // previously used mode stay active unless we drop them here (#855).
  function registerPendingTools(staleNames: readonly string[]): void {
    if (toolsRegistered) return;

    const registeredNames = new Set(pendingTools.map((register) => register()));
    const stale = new Set(staleNames.filter((name) => !registeredNames.has(name)));
    pi.setActiveTools([
      ...new Set([
        ...pi.getActiveTools().filter((name) => !stale.has(name)),
        ...registeredNames,
      ]),
    ]);
    toolsRegistered = true;
  }

  // --- Flags / lifecycle ---

  pi.registerFlag("fff-mode", {
    description: "FFF mode: tools-and-ui | tools-only | override",
    type: "string",
  });

  pi.registerFlag("fff-frecency-db", {
    description: "Path to the frecency database (overrides FFF_FRECENCY_DB env)",
    type: "string",
  });

  pi.registerFlag("fff-history-db", {
    description: "Path to the query history database (overrides FFF_HISTORY_DB env)",
    type: "string",
  });

  pi.registerFlag("fff-enable-root-scan", {
    description:
      "Allow indexing when launched from the filesystem root (also: FFF_ENABLE_ROOT_SCAN env)",
    type: "boolean",
  });

  pi.registerFlag("fff-enable-home-scan", {
    description:
      "Index the home dir when launched from $HOME (default true; disable with --fff-enable-home-scan=false or FFF_ENABLE_HOME_SCAN=0)",
    type: "boolean",
  });

  pi.registerFlag("fff-follow-symlinks", {
    description:
      "Index through directory symlinks, e.g. a git worktree or stow layout (default true; disable with --fff-follow-symlinks=false or FFF_FOLLOW_SYMLINKS=0)",
    type: "boolean",
  });

  pi.registerFlag("fff-warn-home-scan", {
    description:
      "Warn when indexing $HOME (default true; silence with --fff-warn-home-scan=false or FFF_WARN_HOME_SCAN=0)",
    type: "boolean",
  });

  pi.registerFlag("fff-git-repo-only", {
    description:
      "Only index when launched inside a git repository (default false; enable with --fff-git-repo-only or FFF_GIT_REPO_ONLY=1)",
    type: "boolean",
  });

  function reportInitFailure(ctx: ExtensionContext, error: unknown): void {
    ctx.ui.notify(
      `FFF init failed: ${error instanceof Error ? error.message : String(error)}`,
      "error",
    );
  }

  function prepareSession(ctx: ExtensionContext): void {
    activeCwd = ctx.cwd;
    uiCtx = ctx;
    if (toolsRegistered) return;

    // Pi populates extension flag values after loading extensions.
    resolveStartupConfig();

    // FFF-named tools are ours alone, so they are always safe to drop. Override
    // names collide with pi's builtins and are only stale once this session ran
    // in override mode, which is the sole way we could have activated them.
    const staleNames = toolNameList(FFF_TOOL_NAMES);
    let usedOverride = currentMode === "override";

    // Restore persisted mode before registering tools so a saved override
    // can safely change their names after /reload or session resume.
    const modes = sessionModes(ctx.sessionManager?.getEntries());
    if (modes.length > 0) {
      const restored = modes[modes.length - 1];
      if (restored !== currentMode) setMode(restored);
      usedOverride = usedOverride || modes.includes("override");
    }

    initializeFinderFactories();

    // `override` replaces pi's built-in grep/find. With the cwd opted out of
    // indexing that would leave the session without any working workspace
    // search, so keep the FFF names and let the built-ins stand (issue #857).
    const keepBuiltins =
      currentMode === "override" && scanOptOutReason(activeCwd) !== null;
    if (keepBuiltins) toolNames = FFF_TOOL_NAMES;

    // Pruning the override names here would deactivate the built-ins #857 just
    // chose to keep, so only prune once FFF really takes those names over.
    if (usedOverride && !keepBuiltins)
      staleNames.push(...toolNameList(OVERRIDE_TOOL_NAMES));

    registerPendingTools(staleNames);
  }

  pi.on("session_start", async (_event, ctx) => {
    try {
      prepareSession(ctx);
      registerAutocompleteProvider(ctx);

      // The user opted out of indexing this cwd, so skip the picker entirely
      // instead of letting the native refusal surface as an error (issue #857).
      const optOut = scanOptOutReason(activeCwd);
      if (optOut) {
        ctx.ui.notify(optOut, "warning");
        return;
      }

      // Warn when launched from $HOME with home scanning on: indexing a large
      // home tree can run for a long time in the background (issue #743).
      const atHome = enableHomeDirScanning && isHomeDir(activeCwd);
      if (atHome) {
        warnHomeDirScan(activeCwd);
        ctx.ui.setStatus?.(
          HOME_SCAN_STATUS_KEY,
          "Agent is indexing $HOME, this can lead to high CPU",
        );
      }

      const generation = lifecycleId;
      void ensureFinder(activeCwd)
        .then(() => {
          if (generation === lifecycleId && atHome) trackHomeScanStatus();
        })
        .catch((error: unknown) => {
          if (generation === lifecycleId) {
            if (atHome) stopHomeScanStatus();
            reportInitFailure(ctx, error);
          }
        });
    } catch (error: unknown) {
      reportInitFailure(ctx, error);
    }
  });

  // SDK callers can prompt without binding session_start. Prepare on the first
  // agent turn as a fallback so the tools still reach that turn's tool set.
  pi.on("before_agent_start", (_event, ctx) => {
    if (toolsRegistered) return;
    try {
      prepareSession(ctx);
    } catch (error: unknown) {
      reportInitFailure(ctx, error);
    }
  });

  // A ctx captured from a replaced session is stale and throws on access (#948).
  pi.on("session_shutdown", async (_event, ctx) => {
    uiCtx = ctx;
    destroyFinder();
    uiCtx = null;
  });

  // --- Shared render helpers ---

  class CollapsedText implements Component {
    constructor(
      private readonly preview: string,
      private readonly suffix: string,
      private readonly marker: string,
    ) {}

    render(width: number): string[] {
      const availableWidth = Math.max(1, width);
      if (!this.suffix) {
        if (visibleWidth(this.preview) <= availableWidth) return [this.preview];
        const markerWidth = visibleWidth(this.marker);
        if (markerWidth >= availableWidth) {
          return [sliceByColumn(this.marker, 0, availableWidth, true)];
        }
        return [
          `${sliceByColumn(this.preview, 0, availableWidth - markerWidth, true)}${this.marker}`,
        ];
      }

      const suffixWidth = visibleWidth(this.suffix);
      if (suffixWidth >= availableWidth) {
        return [sliceByColumn(this.suffix, 0, availableWidth, true)];
      }

      const previewWidth = availableWidth - suffixWidth - 1;
      if (visibleWidth(this.preview) <= previewWidth) {
        return [`${this.preview} ${this.suffix}`];
      }

      const markerWidth = visibleWidth(this.marker);
      if (previewWidth < markerWidth) return [this.suffix];
      return [
        `${sliceByColumn(this.preview, 0, previewWidth - markerWidth, true)}${this.marker} ${this.suffix}`,
      ];
    }

    invalidate(): void {}
  }

  // Pi wraps returned components in its own click-to-expand MouseRegion and passes
  // the toggled state via options.expanded, so no custom mouse handling is needed.
  const renderCompactTextResult = (
    result: { content?: { type: string; text?: string }[] },
    options: { expanded?: boolean },
    theme: any,
    context: any,
  ): Component => {
    const output = result.content?.find((c) => c.type === "text")?.text?.trim() ?? "";
    if (!output) return new Text(theme.fg("muted", "No output"), 0, 0);

    const lines = output.split("\n");
    const color = context.isError ? "error" : "toolOutput";
    if (options.expanded) {
      return new Text(lines.map((line) => theme.fg(color, line)).join("\n"), 0, 0);
    }

    const suffix =
      lines.length > 1 ? theme.fg("muted", `... (${lines.length - 1} more lines)`) : "";
    return new CollapsedText(
      theme.fg(color, lines[0] ?? ""),
      suffix,
      theme.fg("muted", "..."),
    );
  };

  const renderPreviewResult = (
    result: { content?: { type: string; text?: string }[] },
    options: { expanded?: boolean },
    theme: any,
    context: any,
    maxLines = 15,
  ) => {
    const text = (context.lastComponent as Text | undefined) ?? new Text("", 0, 0);
    const output = result.content?.find((c) => c.type === "text")?.text?.trim() ?? "";
    if (!output) {
      text.setText(theme.fg("muted", "No output"));
      return text;
    }

    const lines = output.split("\n");
    const displayLines = lines.slice(0, options.expanded ? lines.length : maxLines);
    let content = `\n${displayLines.map((line: string) => theme.fg("toolOutput", line)).join("\n")}`;
    if (lines.length > displayLines.length) {
      content += theme.fg(
        "muted",
        `\n... (${lines.length - displayLines.length} more lines)`,
      );
    }
    text.setText(content);
    return text;
  };

  // --- grep tool ---

  const definitionsOnlySchema = Type.Optional(
    Type.Boolean({
      description:
        "Return matching declarations. If none are found, report that and return other matches.",
    }),
  );

  const grepSchema = Type.Object({
    definitions_only: definitionsOnlySchema,
    pattern: Type.String({
      description: "Search pattern (literal text or regex)",
    }),
    path: Type.Optional(
      Type.String({
        description:
          "Path constraint. Directory prefix (src/ or src/foo/), bare filename with extension (main.rs), or glob (*.ts, src/**/*.cc, {src,lib}/**). Applied to the full repo-relative path. Absolute, ~/, and ../ paths outside the workspace are also supported and searched with a separate index.",
      }),
    ),
    exclude: Type.Optional(
      Type.Union([Type.String(), Type.Array(Type.String())], {
        description:
          "Exclude paths (comma/space-separated or array). Same syntax as path: directory prefix ('test/'), filename with extension ('config.json'), or glob ('*.min.js', '**/*.{rs,go}'). A leading '!' is optional and ignored — both 'test/' and '!test/' work. Example: 'test/,*.min.js,!vendor/'.",
      }),
    ),
    caseSensitive: Type.Optional(
      Type.Boolean({
        description:
          "Force case-sensitive matching. Default uses smart-case (case-insensitive when pattern is all lowercase).",
      }),
    ),
    context: Type.Optional(
      Type.Number({
        description: `Context lines before+after each match (0-${GREP_CONTEXT_MAX})`,
      }),
    ),
    limit: Type.Optional(
      Type.Number({
        description: `Max matches (default ${DEFAULT_GREP_LIMIT})`,
      }),
    ),
    cursor: Type.Optional(
      Type.String({ description: "Pagination cursor from previous result" }),
    ),
  });

  queueTool(() => toolNames.grep, {
    description: `Grep file contents. Smart-case, auto-detects regex vs literal, git-aware. Results are ranked by frecency (most-accessed files first); matches within a file stay in source order. Default limit ${DEFAULT_GREP_LIMIT}.`,
    promptSnippet: "Grep contents",
    promptGuidelines: (names) => [
      `${names.grep}: prefer bare identifiers as patterns. Literal queries are most efficient.`,
      `${names.grep}: use definitions_only: true to try declarations, exact matches, fuzzy declarations, then fuzzy matches. Exact stages finish before fallback; fuzzy stages have a two-second budget. Empty stages advance with a notice.`,
      `${names.grep}: if all stages find nothing, the tool suggests files from a broader search while preserving exclusions. Suggestions are not declaration results.`,
      `${names.grep}: keep module words in path, e.g. '**/*billing*client*/**'. Use exclude for noise ('test/,*.min.js').`,
      `${names.grep}: caseSensitive: true when you need exact case (smart-case otherwise).`,
      `${names.grep}: returned source lines verify declaration locations. Do not re-read identical lines; read more only for additional context. Ranking includes recency, not semantic relevance.`,
    ],
    parameters: grepSchema,

    async execute(_toolCallId, params, signal) {
      if (signal?.aborted) throw new Error("Operation aborted");

      const pattern = params.pattern;
      const resumed = params.cursor ? getCursor(params.cursor) : undefined;
      const aux = resumed
        ? null
        : await resolveFinderForPath(params.path, pattern, params.exclude);

      const picker =
        resumed?.finder ?? (aux ? aux.finder : await ensureFinder(activeCwd));
      if (picker.isDestroyed)
        throw new Error("Search cursor expired. Start a new search without the cursor.");
      const effectiveLimit = Math.max(1, params.limit ?? DEFAULT_GREP_LIMIT);
      // pageSize caps TOTAL matches across all files (soft cap: the current file
      // is always finished first). maxMatchesPerFile stays decoupled at the engine
      // default so same-file overflow remains reachable via cursor (#825).
      const pageSize = Math.min(effectiveLimit, GREP_PAGE_SIZE_MAX);
      const context = clampContext(params.context);
      let query =
        resumed?.query ??
        (aux ? aux.query : buildQuery(params.path, pattern, params.exclude, activeCwd));

      // Auto-detect: regex if the pattern has regex metacharacters AND parses
      // as a valid regex, otherwise plain literal. The fuzzy fallback below
      // only kicks in for plain mode — regex queries are intentional.
      const hasRegexSyntax = pattern !== pattern.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

      let mode: GrepMode = resumed?.mode ?? (hasRegexSyntax ? "regex" : "plain");
      if (mode === "regex") {
        try {
          new RegExp(pattern);
        } catch {
          mode = "plain";
        }
      }

      // Guard: the agent keeps calling grep with '.*' or similar wildcard-only regex
      // to try to read a whole file. That's not what grep is for — return a terse error
      // steering them to a real pattern, preventing dozens of wasted retries.
      const p = pattern.trim();
      const isWildcardOnly =
        hasRegexSyntax &&
        /^(?:[.^$]*(?:[.][*+?]|\*|\+)[.^$]*|[.^$\s]*|\.\*\??|\.\*[+?]?|\.\+\??|\.|\*|\?)$/.test(
          p,
        );

      if (isWildcardOnly) {
        return {
          content: [
            {
              type: "text",
              text: `Pattern '${params.pattern}' matches everything — grep needs a concrete substring or identifier. Example: \`pattern: 'MyClass'\` or \`pattern: 'export function'\`.`,
            },
          ],
          details: { totalMatched: 0, totalFiles: 0 },
        };
      }

      // caseSensitive override flips smartCase off; omitting it keeps smart-case
      // (case-insensitive when pattern is all lowercase).
      const smartCase = params.caseSensitive !== true;
      let stage = resumed?.stage ?? (params.definitions_only ? "definitions" : "normal");
      const preferDefinitions = stage !== "normal";
      const suggestion = preferDefinitions
        ? (resumed?.suggestion ?? {
            query: buildQuery(undefined, pattern, params.exclude, aux?.root ?? activeCwd),
            pattern,
            mode,
          })
        : undefined;
      const foundMatches = resumed?.foundMatches ?? false;
      const options = {
        smartCase,
        maxMatchesPerFile: GREP_MAX_MATCHES_PER_FILE,
        pageSize,
        beforeContext: context,
        afterContext: context,
        timeBudgetMs: GREP_TIME_BUDGET_MS,
      };
      let result: GrepResult;
      let nativeCursor = resumed?.cursor ?? null;
      for (;;) {
        if (signal?.aborted) throw new Error("Operation aborted");
        if (isFuzzyGrepStage(stage)) mode = "fuzzy";
        const page = picker.grep(query, {
          ...options,
          mode,
          cursor: nativeCursor,
          classifyDefinitions:
            stage === "definitions" || stage === "fuzzy_definitions"
              ? "definition_only"
              : "classify",
          // Fuzzy stages read every candidate file, so bound each one on large indexes.
          ...(isFuzzyGrepStage(stage)
            ? { timeBudgetMs: FUZZY_STAGE_BUDGET_MS, enforceTimeBudget: true }
            : {}),
        });
        if (!page.ok) throw new Error(page.error);
        result = page.value;
        if (isFuzzyGrepStage(stage) && !foundMatches && result.items.length === 0)
          result.nextCursor = null;
        const next = nextGrepStage(stage);
        if (result.items.length > 0 || result.nextCursor || foundMatches || !next) break;
        stage = next;
        nativeCursor = null;
      }
      if (stage === "definitions") result.items = exactDefinitionsFirst(result.items);
      let fuzzyNotice: string | null = null;

      // if we hit the timeout do not run the fuzzy fallback
      // cause it will only consumer more time
      if (
        result.items.length === 0 &&
        !result.nextCursor &&
        !params.cursor &&
        !preferDefinitions &&
        mode !== "regex"
      ) {
        // When the caller pinned a specific file (path has an extension), the
        // fuzzy fallback broadens across the whole picker — the file may just
        // be misnamed. For directory constraints (or no path), we keep the
        // constrained query so the fallback does not leak matches from
        // excluded / out-of-scope directories.
        const lastSeg = params.path?.split(/[\\/]/).pop() ?? "";
        const pathTargetsFile = /\.[a-zA-Z][a-zA-Z0-9]{0,9}$/.test(lastSeg);
        const fuzzyQuery = pathTargetsFile ? pattern : query;
        const fuzzy = picker.grep(fuzzyQuery, {
          mode: "fuzzy",
          smartCase,
          maxMatchesPerFile: GREP_MAX_MATCHES_PER_FILE,
          pageSize,
          cursor: null,
          beforeContext: 0,
          afterContext: 0,
          classifyDefinitions: "classify",
          timeBudgetMs: GREP_TIME_BUDGET_MS,
        });

        if (fuzzy.ok && fuzzy.value.items.length > 0) {
          fuzzyNotice = `0 exact matches. Maybe you meant this?`;
          result = fuzzy.value;
          mode = "fuzzy";
          query = fuzzyQuery;
        }
      }

      let output = formatGrepOutput(result);
      if (
        suggestion &&
        !foundMatches &&
        result.items.length === 0 &&
        !result.nextCursor
      ) {
        const suggested = suggestOtherFiles(picker, suggestion, query, smartCase, signal);
        if (suggested) {
          return {
            content: [{ type: "text", text: suggested }],
            details: { totalMatched: 0, totalFiles: result.totalFiles },
          };
        }
      }
      const notices: string[] = [];
      if (result.regexFallbackError) {
        notices.push(`Invalid regex: ${result.regexFallbackError}, used literal match`);
      }
      if (result.nextCursor) {
        const cursor = storeCursor({
          cursor: result.nextCursor,
          finder: picker,
          stage,
          foundMatches: foundMatches || result.items.length > 0,
          mode,
          query,
          suggestion,
        });
        notices.push(`Continue with cursor="${cursor}"`);
      }

      if (notices.length > 0) output += `\n\n[${notices.join(". ")}]`;
      if (fuzzyNotice) output = `[${fuzzyNotice}]\n${output}`;
      if (preferDefinitions && (!foundMatches || isFuzzyGrepStage(stage))) {
        const notice =
          result.items.length === 0 && !result.nextCursor && !foundMatches
            ? "No matching definitions or other matches found."
            : grepStageNotice(stage);
        if (notice) output = `[${notice}]\n${output}`;
      }

      return {
        content: [{ type: "text", text: output }],
        details: {
          totalMatched: result.totalMatched,
          totalFiles: result.totalFiles,
        },
      };
    },

    renderCall(args, theme, context) {
      const pattern = args?.pattern ?? "";
      const path = args?.path ?? ".";
      let content =
        theme.fg("toolTitle", theme.bold(getRenderToolName(context, toolNames.grep))) +
        " " +
        theme.fg("accent", `/${pattern}/`) +
        theme.fg("toolOutput", ` in ${path}`);
      const options: string[] = [];
      if (args?.limit !== undefined) options.push(`limit ${args.limit}`);
      if (args?.context !== undefined) options.push(`context ${args.context}`);
      if (options.length > 0)
        content += theme.fg("toolOutput", ` (${options.join(", ")})`);
      if (args?.cursor) content += theme.fg("muted", ` (page)`);
      return new CollapsedText(content, "", theme.fg("muted", "..."));
    },

    renderResult(result, options, theme, context) {
      return renderCompactTextResult(result, options, theme, context);
    },
  });

  // --- find tool ---

  const findSchema = Type.Object({
    pattern: Type.String({
      description:
        "Fuzzy filename search and glob search. Frecency-ranked, git-aware. Multi-word = narrower (AND) not bound to order, use for multi word related concept search. Prefer this over ls/find/bash as the first exploration step whenever the user names a concept, feature, or symbol — it surfaces the relevant files in one call. Only use ls/read on a directory when you specifically need the alphabetical layout of an unknown repo, or when a concept search returned nothing.",
    }),
    path: Type.Optional(
      Type.String({
        description:
          "Path constraint. Directory prefix (src/ or src/foo/), bare filename with extension (main.rs), or glob (*.ts, src/**/*.cc, {src,lib}/**). Applied to the full repo-relative path. Absolute, ~/, and ../ paths outside the workspace are also supported and searched with a separate index.",
      }),
    ),
    exclude: Type.Optional(
      Type.Union([Type.String(), Type.Array(Type.String())], {
        description:
          "Exclude paths (comma/space-separated or array). Same syntax as path: directory prefix ('test/'), filename with extension ('config.json'), or glob ('*.min.js', '**/*.{rs,go}'). A leading '!' is optional and ignored — both 'test/' and '!test/' work. Example: 'test/,*.min.js,!vendor/'.",
      }),
    ),
    limit: Type.Optional(
      Type.Number({
        description: `Max results per page (default ${DEFAULT_FIND_LIMIT})`,
      }),
    ),
    cursor: Type.Optional(
      Type.String({ description: "Pagination cursor from previous result" }),
    ),
  });

  queueTool(() => toolNames.find, {
    description: `Fuzzy path search and glob search. Matches against the whole repo-relative path, not just the filename. Frecency-ranked, git-aware. Multi-word = narrower (AND). Default limit ${DEFAULT_FIND_LIMIT}.`,
    promptSnippet: "Find files by path or glob",
    promptGuidelines: (names) => [
      `${names.find}: matches the WHOLE path, not just the filename — \`profile\` hits \`chrome/browser/profiles/x.cc\` too.`,
      `${names.find}: keep queries to 1-2 terms; extra words narrow.`,
      `${names.find}: use for paths, not content. Use ${names.grep} for content.`,
      `${names.find}: for exact path matches use a glob in \`path\` — e.g. path: '**/profile.h' for exact filename, or path: 'src/**/profile.h' scoped to a subtree. Bare patterns are fuzzy.`,
      `${names.find}: to list everything inside a directory, pass path: 'dir/**' with an empty or wildcard pattern instead of using pattern alone.`,
      `${names.find}: use exclude: 'test/,*.min.js' to cut noise in large repos.`,
    ],
    parameters: findSchema,

    async execute(_toolCallId, params, signal) {
      if (signal?.aborted) throw new Error("Operation aborted");

      // if resumed we use the same picker as before
      const resumed = params.cursor ? getFindCursor(params.cursor) : undefined;
      const pool = auxPool;
      if (!pool) throw new Error("FFF auxiliary finder pool is not initialized");
      const aux = resumed
        ? resumed.auxRoot
          ? {
              finder: (await pool.acquire(resumed.auxRoot, { exact: true })).finder,
              root: resumed.auxRoot,
            }
          : null
        : await resolveFinderForPath(params.path, params.pattern, params.exclude);

      const picker = aux ? aux.finder : await ensureFinder(activeCwd);
      const effectiveLimit = resumed
        ? resumed.pageSize
        : Math.max(1, params.limit ?? DEFAULT_FIND_LIMIT);

      const query = resumed
        ? resumed.query
        : aux && "query" in aux
          ? (aux as { query: string }).query
          : buildQuery(params.path, params.pattern, params.exclude, activeCwd);

      const pattern = resumed ? resumed.pattern : params.pattern;
      const pageIndex = resumed?.nextPageIndex ?? 0;
      const auxRoot = resumed?.auxRoot ?? aux?.root;

      const searchResult = picker.fileSearch(query, {
        pageIndex,
        pageSize: effectiveLimit,
      });
      if (!searchResult.ok) throw new Error(searchResult.error);

      const result = searchResult.value;
      const formatted = formatFindOutput(result, effectiveLimit, pattern);
      let output = formatted.output;

      // Infer hasMore: native fileSearch fills pageSize when more results
      // exist, so if we got a full page AND totalMatched exceeds what we've
      // shown so far there's another page to fetch.
      const shownSoFar = pageIndex * effectiveLimit + result.items.length;
      const hasMore =
        result.items.length >= effectiveLimit && result.totalMatched > shownSoFar;

      const notices: string[] = [];
      if (formatted.weak && formatted.shownCount > 0)
        notices.push(
          `Query "${pattern}" produced only weak scattered fuzzy matches. Output capped at ${formatted.shownCount}/${result.totalMatched}.`,
        );

      if (!formatted.weak && hasMore) {
        const remaining = result.totalMatched - shownSoFar;
        const cursorId = storeFindCursor({
          query,
          pattern,
          pageSize: effectiveLimit,
          nextPageIndex: pageIndex + 1,
          auxRoot,
        });
        notices.push(
          `${remaining} more match${remaining === 1 ? "" : "es"} available. cursor="${cursorId}" to continue`,
        );
      }

      if (notices.length > 0) output += `\n\n[${notices.join(". ")}]`;
      return {
        content: [{ type: "text", text: output }],
        details: {
          totalMatched: result.totalMatched,
          totalFiles: result.totalFiles,
          pageIndex,
          hasMore,
        },
      };
    },

    renderCall(args, theme, context) {
      const pattern = args?.pattern ?? "";
      const path = args?.path ?? ".";
      let content =
        theme.fg("toolTitle", theme.bold(getRenderToolName(context, toolNames.find))) +
        " " +
        theme.fg("accent", pattern) +
        theme.fg("toolOutput", ` in ${path}`);
      if (args?.limit !== undefined)
        content += theme.fg("toolOutput", ` (limit ${args.limit})`);
      if (args?.cursor) content += theme.fg("muted", ` (page)`);
      return new CollapsedText(content, "", theme.fg("muted", "..."));
    },

    renderResult(result, options, theme, context) {
      return renderCompactTextResult(result, options, theme, context);
    },
  });

  // --- multi_grep tool ---
  // My latest tests are showing that the multi grep tool is only harmful, trying to get rid of it
  const enableMultiGrep = process.env.PI_FFF_MULTIGREP === "1";

  if (enableMultiGrep) {
    const multiGrepSchema = Type.Object({
      definitions_only: definitionsOnlySchema,
      patterns: Type.Array(Type.String(), {
        description:
          "Literal patterns (OR). Include snake_case/camelCase/PascalCase variants.",
      }),
      constraints: Type.Optional(
        Type.String({ description: "File filter, e.g. '*.{ts,tsx} !test/'" }),
      ),
      context: Type.Optional(
        Type.Number({
          description: `Context lines before+after (0-${GREP_CONTEXT_MAX})`,
        }),
      ),
      limit: Type.Optional(
        Type.Number({
          description: `Max matches (default ${DEFAULT_GREP_LIMIT})`,
        }),
      ),
      cursor: Type.Optional(Type.String({ description: "Pagination cursor" })),
    });

    queueTool(() => toolNames.multiGrep, {
      description:
        "Search file contents for ANY of multiple literal patterns (OR, SIMD Aho-Corasick). Faster than regex alternation.",
      promptSnippet: "Multi-pattern OR content search",
      promptGuidelines: (names) => [
        `${names.multiGrep}: use when searching for several identifiers at once.`,
        `${names.multiGrep}: include all naming-convention variants (snake/camel/Pascal).`,
        `${names.multiGrep}: patterns are literal. Use constraints for file filters.`,
        `${names.multiGrep}: use definitions_only: true to find declarations; if none are found, the tool returns other matches with a notice.`,
      ],
      parameters: multiGrepSchema,

      async execute(_toolCallId, params, signal) {
        if (signal?.aborted) throw new Error("Operation aborted");
        if (!params.patterns?.length)
          throw new Error("patterns array must have at least 1 element");

        const resumed = params.cursor ? getCursor(params.cursor) : undefined;
        const f = resumed?.finder ?? (await ensureFinder(activeCwd));
        if (f.isDestroyed)
          throw new Error(
            "Search cursor expired. Start a new search without the cursor.",
          );
        const effectiveLimit = Math.max(1, params.limit ?? DEFAULT_GREP_LIMIT);
        const pageSize = Math.min(effectiveLimit, GREP_PAGE_SIZE_MAX);
        const context = clampContext(params.context);

        let stage =
          resumed?.stage ?? (params.definitions_only ? "definitions" : "normal");
        const foundMatches = resumed?.foundMatches ?? false;
        const options = {
          patterns: params.patterns,
          constraints: params.constraints,
          maxMatchesPerFile: GREP_MAX_MATCHES_PER_FILE,
          pageSize,
          smartCase: true,
          cursor: resumed?.cursor ?? null,
          beforeContext: context,
          afterContext: context,
        };
        const grepResult = f.multiGrep({
          ...options,
          classifyDefinitions: stage === "definitions" ? "definition_only" : "off",
        });

        if (!grepResult.ok) throw new Error(grepResult.error);

        let result = grepResult.value;
        const definitionsFallback =
          stage === "definitions" &&
          !foundMatches &&
          result.items.length === 0 &&
          !result.nextCursor;
        if (definitionsFallback) {
          const fallback = f.multiGrep({
            ...options,
            cursor: null,
            classifyDefinitions: "off",
          });
          if (!fallback.ok) throw new Error(fallback.error);
          result = fallback.value;
          stage = "references";
        }
        if (stage === "definitions") result.items = exactDefinitionsFirst(result.items);
        let output = formatGrepOutput(result);

        const notices: string[] = [];
        if (result.items.length >= effectiveLimit)
          notices.push(`${effectiveLimit}+ matches (refine patterns)`);
        if (result.nextCursor) {
          const cursor = storeCursor({
            cursor: result.nextCursor,
            finder: f,
            stage,
            foundMatches: foundMatches || result.items.length > 0,
          });
          notices.push(`More available. cursor="${cursor}" to continue`);
        }

        if (notices.length > 0) output += `\n\n[${notices.join(". ")}]`;
        if (definitionsFallback) {
          const notice =
            result.items.length > 0 || result.nextCursor
              ? "No matching definitions found. Showing other matches:"
              : "No matching definitions or other matches found.";
          output = `[${notice}]\n${output}`;
        }

        return {
          content: [{ type: "text", text: output }],
          details: {
            totalMatched: result.totalMatched,
            totalFiles: result.totalFiles,
            patterns: params.patterns,
          },
        };
      },

      renderCall(args, theme, context) {
        const text = (context.lastComponent as Text | undefined) ?? new Text("", 0, 0);
        const patterns = args?.patterns ?? [];
        const constraints = args?.constraints;
        let content =
          theme.fg(
            "toolTitle",
            theme.bold(getRenderToolName(context, toolNames.multiGrep)),
          ) +
          " " +
          theme.fg("accent", patterns.map((p: string) => `"${p}"`).join(", "));
        if (constraints) content += theme.fg("toolOutput", ` (${constraints})`);
        if (args?.cursor) content += theme.fg("muted", ` (page)`);
        text.setText(content);
        return text;
      },

      renderResult(result, options, theme, context) {
        return renderPreviewResult(result, options, theme, context, 15);
      },
    });
  } // end if (enableMultiGrep)

  // --- commands ---

  pi.registerCommand("fff-mode", {
    description: "Show or set FFF mode: /fff-mode [tools-and-ui | tools-only | override]",
    handler: async (args, ctx) => {
      if (!toolsRegistered) {
        try {
          prepareSession(ctx);
        } catch (error: unknown) {
          reportInitFailure(ctx, error);
          return;
        }
      }

      const arg = (args || "").trim();

      // No args - show current mode
      if (!arg) {
        const mode = getMode();
        const flag = pi.getFlag("fff-mode") ?? "unset";
        ctx.ui.notify(`Current mode: '${mode}' (flag: ${flag})`, "info");
        return;
      }

      // Validate and set mode
      if (!VALID_MODES.includes(arg as FffMode)) {
        ctx.ui.notify(`Usage: /fff-mode [${VALID_MODES.join(" | ")}]`, "warning");
        return;
      }

      const newMode = arg as FffMode;
      const oldMode = getMode();
      pi.appendEntry("fff-mode", { mode: newMode });

      if ((oldMode === "override") !== (newMode === "override")) {
        ctx.ui.notify(
          `Mode '${newMode}' saved. Run /reload to apply the tool name change.`,
          "info",
        );
        return;
      }

      setMode(newMode);
      ctx.ui.notify(`Mode changed: '${oldMode}' → '${newMode}'`, "info");
    },
  });

  pi.registerCommand("fff-health", {
    description: "Show FFF file finder health and status",
    handler: async (_args, ctx) => {
      if (!mainFinder || mainFinder.isDestroyed) {
        ctx.ui.notify("FFF not initialized", "warning");
        return;
      }

      const health = mainFinder.healthCheck();
      if (!health.ok) {
        ctx.ui.notify(`Health check failed: ${health.error}`, "error");
        return;
      }

      const lines = [
        `FFF v${health.value.version}`,
        `Mode: ${getMode()}`,
        `Git: ${health.value.git.repositoryFound ? `yes (${health.value.git.workdir ?? "unknown"})` : "no"}`,
        `Picker: ${health.value.filePicker.initialized ? `${health.value.filePicker.indexedFiles ?? 0} files` : "not initialized"}`,
        `Frecency: ${health.value.frecency.initialized ? "active" : "disabled"}`,
        `Query tracker: ${health.value.queryTracker.initialized ? "active" : "disabled"}`,
      ];

      const progress = mainFinder.getScanProgress();
      if (progress.ok) {
        lines.push(
          `Scanning: ${progress.value.isScanning ? "yes" : "no"} (${progress.value.scannedFilesCount} files)`,
        );
      }

      ctx.ui.notify(lines.join("\n"), "info");
    },
  });

  pi.registerCommand("fff-rescan", {
    description: "Trigger FFF to rescan files",
    handler: async (_args, ctx) => {
      if (!mainFinder || mainFinder.isDestroyed) {
        ctx.ui.notify("FFF not initialized", "warning");
        return;
      }

      const result = mainFinder.scanFiles();
      if (!result.ok) {
        ctx.ui.notify(`Rescan failed: ${result.error}`, "error");
        return;
      }

      ctx.ui.notify("FFF rescan triggered", "info");
    },
  });
}

// Every mode this session selected via /fff-mode, oldest first.
function sessionModes(entries: unknown): FffMode[] {
  if (!Array.isArray(entries)) return [];

  const modes: FffMode[] = [];
  for (const entry of entries as {
    type?: string;
    customType?: string;
    data?: unknown;
  }[]) {
    if (entry?.type !== "custom" || entry.customType !== "fff-mode") continue;
    const mode = (entry.data as { mode?: unknown } | undefined)?.mode;
    if (typeof mode === "string" && VALID_MODES.includes(mode as FffMode)) {
      modes.push(mode as FffMode);
    }
  }
  return modes;
}

function suggestOtherFiles(
  picker: FileFinderApi,
  suggestion: { query: string; pattern: string; mode: GrepMode },
  scopedQuery: string,
  smartCase: boolean,
  signal?: AbortSignal,
): string | undefined {
  if (signal?.aborted) throw new Error("Operation aborted");
  if (suggestion.query !== scopedQuery) {
    const result = picker.grep(suggestion.query, {
      mode: suggestion.mode,
      smartCase,
      classifyDefinitions: "off",
      pageSize: 3,
      maxMatchesPerFile: 1,
      timeBudgetMs: 100,
      enforceTimeBudget: true,
      beforeContext: 0,
      afterContext: 0,
    });
    if (!result.ok) throw new Error(result.error);
    const files = [...new Set(result.value.items.map((item) => item.relativePath))].slice(
      0,
      3,
    );
    if (files.length) {
      return `No matches in the requested scope. These files elsewhere in the indexed project contain the pattern:\n${files.join("\n")}`;
    }
  }
  if (signal?.aborted) throw new Error("Operation aborted");
  if (!suggestion.pattern.trim()) return;
  const result = picker.fileSearch(suggestion.query, { pageSize: 3 });
  if (!result.ok) throw new Error(result.error);
  const files = result.value.items
    .filter(
      (_, index) =>
        (result.value.scores[index]?.baseScore ?? 0) > suggestion.pattern.length * 10,
    )
    .map((item) => item.relativePath);
  if (files.length) {
    return `No matching definitions or other matches found in the requested scope. These filenames may be relevant; their contents are unverified:\n${files.join("\n")}`;
  }
}

function nextGrepStage(stage: GrepStage): GrepStage | undefined {
  switch (stage) {
    case "definitions":
      return "references";
    case "references":
      return "fuzzy_definitions";
    case "fuzzy_definitions":
      return "fuzzy_matches";
    default:
      return undefined;
  }
}

// Exact declarations lead each file, and files containing them lead the page.
function exactDefinitionsFirst(items: GrepResult["items"]): GrepResult["items"] {
  const encoder = new TextEncoder();
  const exact = new Set<GrepResult["items"][number]>();
  const files = new Map<string, { order: number; exact: boolean }>();
  for (const item of items) {
    let file = files.get(item.relativePath);
    if (!file) {
      file = { order: files.size, exact: false };
      files.set(item.relativePath, file);
    }
    const line = encoder.encode(item.lineContent);
    if (item.matchRanges.some(([start, end]) => declaresWord(line, start, end))) {
      exact.add(item);
      file.exact = true;
    }
  }
  return [...items].sort((a, b) => {
    const aFile = files.get(a.relativePath)!;
    const bFile = files.get(b.relativePath)!;
    return (
      Number(!aFile.exact) - Number(!bFile.exact) ||
      aFile.order - bFile.order ||
      Number(!exact.has(a)) - Number(!exact.has(b))
    );
  });
}

function isFuzzyGrepStage(stage: GrepStage): boolean {
  return stage === "fuzzy_definitions" || stage === "fuzzy_matches";
}

function grepStageNotice(stage: GrepStage): string | undefined {
  switch (stage) {
    case "references":
      return "No matching definitions found. Showing other matches:";
    case "fuzzy_definitions":
      return "No exact matches found. Maybe you meant these definitions:";
    case "fuzzy_matches":
      return "No exact matches or approximate definitions found. Maybe you meant these other matches:";
    default:
      return undefined;
  }
}

// A whole word before any parameter, type or value list approximates the declared name.
function declaresWord(line: Uint8Array, start: number, end: number): boolean {
  if (start >= end || isWordByte(line[start - 1]) || isWordByte(line[end])) return false;
  for (let i = 0; i < start; i++) {
    const byte = line[i];
    if (byte === 0x28 || byte === 0x3c || byte === 0x3d) return false;
    if (byte === 0x3a && line[i - 1] !== 0x3a && line[i + 1] !== 0x3a) return false;
  }
  return true;
}

function isWordByte(byte: number | undefined): boolean {
  if (byte === undefined) return false;
  const lower = byte | 0x20;
  return (
    byte === 0x5f || (byte >= 0x30 && byte <= 0x39) || (lower >= 0x61 && lower <= 0x7a)
  );
}
