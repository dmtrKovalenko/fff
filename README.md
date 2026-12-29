<a href="./assets/logo-orange.png"><img alt="FFF" src="./assets/logo-orange.png" width="300"></a>

<p>
  <i>A file search toolkit for humans and AI agents. Really fast.</i>
</p>

Typo-resistant path and content search, frequency-ranked file access, a background watcher, and a lightweight in-memory content index. Way faster than CLIs like ripgrep and fzf in any long-running process that searches more than once.

Powers file search in [opencode](http://github.com/anomalyco/opencode/), [nushell](https://github.com/nushell/nushell), and many more amazing projects!

Originally started as [Neovim plugin](#neovim-plugin) people loved, but it turned out that plenty of AI harnesses and code editors need the same thing: accurate, fast file search as a library. That is what fff is.
<p>
<a href="https://trendshift.io/repositories/26711?utm_source=repository-badge&amp;utm_medium=badge&amp;utm_campaign=badge-repository-26711" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/repositories/26711" alt="dmtrKovalenko%2Ffff | Trendshift" width="250" height="55"/></a>
</p>

---

## Sponsors

fff is MIT and open source forever. Development is supported by:

<table>
  <tr>
    <td align="center" width="110"><sub><b>💎<br>DIAMOND</b></sub></td>
    <td align="center" width="420"><a href="https://anoma.ly"><img alt="Anomaly" src="./assets/sponsors/anomaly.png" width="400"></a></td>
    <td><b><a href="https://anoma.ly">Anomaly</a></b><br><sub>The team behind <a href="https://opencode.ai">opencode</a>.</sub></td>
  </tr>
</table>

<sub>Use and enjoy fff? <a href="mailto:dmitriy@iusevimbtw.com">Become a sponsor to get your features/fixes the highest priority</a>.</sub>

---

Pick what you are interested in:

<details id="command-line">
<summary>
<h2>Command line</h2>
</summary>

`fff-rg` is a standalone build of [ripgrep 16.0.0](https://github.com/BurntSushi/ripgrep/tree/16.0.0) with optional FFF search features. Run `make build-cli` and put `target/release/fff-rg` on your `PATH`. You don't need an installed copy of `rg`.

```sh
fff-rg -n -g '*.rs' 'fn .*search' src
fff-rg --files --hidden
cat README.md | fff-rg -i search
fff-rg --help          # ripgrep options
fff-rg --fff-help      # FFF options
```

By default, a search walks the requested paths on demand. It never builds an index or starts a background process. Ripgrep handles arguments, configuration, ignore rules, stdin, printing and exit codes.

### Use as `rg` in Codex or another harness

`make build-rg` puts the same executable in `target/rg-shim/rg` (`rg.exe` on Windows). Pick the binary at each launch. The arguments, working directory and stdio stay the same.

```rust
let mut cmd = if use_fff {
    picker.rg_command(&fff_rg)
} else {
    std::process::Command::new(&bundled_rg)
};
let status = cmd.args(args).status()?;
```

Use absolute binary paths and a `SharedFilePicker::with_rg_index()` with content indexing enabled. `rg_command` selects that picker's current socket without waiting for a lock or an index build. If the index is unavailable, the CLI reads the files on demand.

For Codex `command/exec`, set `command[0]` to the replacement and `env.FFF_RG_SOCKET` to the path from `picker.rg_socket()`. For shell commands, put the replacement's directory first on the **child's** `PATH`. Pass an empty socket path when the picker isn't ready. An empty, stale or inaccessible socket forces an on-demand search. Leave the variable unset for automatic discovery.

If the harness uses a fixed executable, set `FFF_RG=0` for a call to run the embedded ripgrep with all FFF options and index access disabled. No second executable or restart is needed.

### Share a live index on Unix

Start a host built from this version of FFF with content indexing enabled. Choose one of these commands.

```sh
FFF_RG_SHARE=1 nvim                    # open the FFF picker
FFF_RG_SHARE=1 fff-mcp --content-indexing
fff-rg --fff-serve .                   # dedicated foreground host, Ctrl-C to stop
```

Rust hosts can create a `SharedFilePicker::with_rg_index()` and set `FilePickerOptions::enable_content_indexing`. Clients discover ready pickers at the search root or a parent directory. Use `--debug` to see whether a picker helped or `--fff-no-index` to bypass discovery. Windows searches on demand.

For eligible searches, the CLI sends a required part of the pattern to the picker. The picker returns a bitmap of possible matches and passes a read-only file descriptor over a private Unix socket. Ripgrep still walks the directory. A file is skipped only if its device, inode, size and timestamps match the indexed version. New or changed files, unavailable hosts, and queries that need a full scan fall back to ordinary reads. Use `--fff-no-index` on filesystems that don't reliably update change times.

Both processes must run as the same user. Set `FFF_RG_DIR` on both to use a private absolute socket directory instead of `/tmp/fff-rg-<uid>`. Set `FFF_RG_NO_INDEX=1` to disable discovery for all searches.

### Search declarations or retry a typo

```sh
fff-rg --fff-definitions -n FilePicker .
fff-rg --fff-fuzzy-fallback --fff-definitions FilePikcer .
```

These options work with or without an index. `--fff-definitions` uses FFF's language rules to select matches on declared names in lines up to 256 bytes. `--fff-fuzzy-fallback` retries one ASCII identifier of 3–64 bytes only if the entire exact search returned no matches and no errors. Both options require a line-based search of files with the default regex engine. Fuzzy search reports at most one span in the first 512 bytes of each line and cannot retry stdin or modes that print on a miss, such as JSON.

The [CLI source](./crates/fff-rg/) includes the published ripgrep crate and its [MIT license](./crates/fff-rg/vendor/LICENSE-MIT). The build checks the archive checksum and applies a [small patch](./crates/fff-rg/vendor/fff.patch) to the upstream driver and tests. `make test-cli` runs the bundled ripgrep suite and FFF integration tests.

### Compare with stock ripgrep

The [comparison tools](./crates/fff-rg/checks/) use Unix and Python 3.12+. They build a separate, unmodified ripgrep from the pinned crate and its lockfile. To use an installed ripgrep of the same version with PCRE2, pass `CLI_ARGS='--rg /path/to/rg'`.

```sh
make test-cli-parity    # edit a temporary tree while its picker stays live
make test-cli-mutants   # also introduce deliberate bugs in temporary source copies
make bench-cli         # compare warm searches on cached Rust sources

make test-cli-parity CLI_ARGS='--seed 12345 --seeds 10 --steps 100'
make test-cli-parity CLI_ARGS='--corpus .'   # check every path listed by rg
make bench-cli CLI_ARGS='--corpus . --pattern FilePicker --pattern fn'
make bench-cli CLI_ARGS='--sample 100 --trials 6'
```

The parity check compares indexed and on-demand searches with stock ripgrep after each edit. It checks NUL-delimited paths as bytes, including duplicates, plus ordered output, JSON records, diagnostics and exit codes. Only JSON timing fields are discarded. A failure reports the seed, edit, command and examples of missing or extra paths. The check requires evidence of pruning before and after the edits. Fuzzy fallback and declaration filtering are off because they change which matches to return.

Add `--corpus DIR` to check a directory without editing it. The check compares `--files`, then verifies that a search for any byte finds every nonempty listed file, including binaries. It also tries up to 64 printable byte pairs from the files and reports how many distinct paths turn up while the index skips other files. Keep the directory unchanged during the check. Use `--corpus` alone for the cached Rust sources. All edits still happen in a separate temporary tree.

The mutation check builds one defective version at a time. A defect counts as detected only when the CLI returns different files. Crashes, build failures and undetected defects fail the check. Linux CI runs both checks.

The benchmark reads the supplied corpus without editing it. It varies execution order, compares file lists on every run and reports index startup separately. `--sample N` draws one distinct ASCII identifier from each of N files listed by ripgrep. Each search must find the file it came from. The gain depends on how many reads the index avoids. `--files` uses ripgrep's own directory walk.

</details>

<details id="mcp-server">
<summary>
<h2>MCP server</h2>
</summary>

Works with Claude Code, Codex, OpenCode, Cursor, Cline, and any MCP-capable client. A resident Rust index supports file discovery and content search across tool calls.

![Measured search time and tokens for FFF MCP versus normal shell search](./chart.png)

The chart compares warm FFF MCP with shell search in the small and big repos. Startup and indexing are excluded.

Six additional tasks were held out from tuning in the small repo. The big repo appears in the main comparison above, but did not have a separate held-out run.

| Held-out model | Shell time | FFF time | Shell tokens | FFF tokens |
| --- | ---: | ---: | ---: | ---: |
| Opus 5.5 | 10.7 s | 9.0 s | 58.3k | 49.2k |
| GPT-6 Astra | 8.1 s | 9.0 s | 43.9k | 49.3k |

[Held-out chart](scripts/search-benchmark-heldout.png). Both models returned all six expected answers in each recorded search mode. Tokens include cached input.

### One-line install

Linux / macOS:

```bash
curl -L https://dmtrkovalenko.dev/install-fff-mcp.sh | bash
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/dmtrKovalenko/fff/main/install-mcp.ps1 | iex
```

The scripts live at [`install-mcp.sh`](./install-mcp.sh) and [`install-mcp.ps1`](./install-mcp.ps1) if you want to read them first. They print the exact wiring instructions for your client.

### Homebrew (macOS / Linux)

```bash
brew install dmtrKovalenko/fff/fff-mcp
brew upgrade fff-mcp   # after new stable releases
```

Formula lives in [`Formula/fff-mcp.rb`](./Formula/fff-mcp.rb) in this repo and is **auto-bumped on every stable release** (see `bump-homebrew-formula` in [`.github/workflows/release.yaml`](./.github/workflows/release.yaml)). Installs the prebuilt `fff-mcp` binary from [GitHub releases](https://github.com/dmtrKovalenko/fff/releases).

### Codex setup

Register the installed binary using its absolute path, since Codex desktop sessions may not inherit your interactive shell's `PATH`.

Homebrew:

```bash
codex mcp add fff -- "$(brew --prefix)/bin/fff-mcp"
```

One-line installer:

```bash
codex mcp add fff -- "$HOME/.local/bin/fff-mcp"
```

This creates an entry in `~/.codex/config.toml` similar to:

```toml
[mcp_servers.fff]
command = "/opt/homebrew/bin/fff-mcp"
```

Use the actual installed path for your system, then restart Codex or start a new task so it loads the server.

On Codex versions that support `omit_tools_from`, add `omit_tools_from = ["deferred"]` to this server's configuration to expose FFF's tools immediately. This avoids a separate tool-discovery round trip. The measurements above use this setting.

Once the server is connected, ask the agent to "use fff". The MCP tools are `grep`, `find_files`, and `multi_grep`.

### Recommended agent prompt

Drop this into your project's `CLAUDE.md` or equivalent:

```markdown
For any file search or grep in the current git-indexed directory, use fff tools.
Include the known directory or module in the first search. Use definitions_only
for declarations. Read more source only when the returned lines need context.
```

### Definition search

MCP and Pi accept `definitions_only: true` to search declarations. MCP uses `{ "query": "AudioMap", "path": "src/audio", "definitions_only": true }`; Pi's `ffgrep` uses `pattern` instead of `query`. In MCP, use `path` for a known file or directory and `globs` for patterns. MCP's `path` also scopes `find_files`. Inline query constraints remain supported.

An existing checkout-relative `path` anchors the search at the root; otherwise the name matches at any depth. Case or `-`/`_` differences use the indexed spelling with a notice. Missing paths also produce a notice. A definition query drops a filename constraint that matches no indexed file and reports that change.

MCP also accepts ripgrep-style searches without putting scope tokens in the pattern:

```json
{"query":"retry|backoff","mode":"regex","paths":["src","lib"],"globs":["*.rs","!**/tests/**"],"context":3}
```

`mode: "regex"` and `mode: "literal"` preserve the query, including whitespace, and default to case-sensitive matching. `case` also accepts `"insensitive"` and `"smart"`. Without a mode, smart-case and inline constraints remain available. Supplying `paths` or `globs` keeps the query verbatim, so inline constraint tokens become search text. Regex matches stay within one line unless the pattern contains `\n`.

`paths` contains checkout-relative files or directories. Positive `globs` are alternatives; exclusions take priority. `hidden: false` skips hidden paths unless a path or glob explicitly includes them. Globs cannot restore files excluded by the index's ignore rules. Ripgrep-specific `.rgignore` files can also make its file inventory differ.

Grep returns up to 100 matching lines per page by default, 30 with `definitions_only`, and at most 200. Use `maxResults` and the returned cursor to continue, including within a file. `max_matches_per_file` explicitly limits matches per file. Small content result sets include bounded surrounding source automatically. `context`, `before_context`, and `after_context` request explicit context; overlapping windows are merged. Set `context: 0` for matching lines only.

`find_files` matches path fragments before approximate filenames. Its default mode treats hyphens and underscores alike. Set `mode: "glob"` or `mode: "regex"` for exact path filtering, with the same `paths`, `globs`, and `hidden` options. Its optional `filters` array applies additional path regexes, like `rg --files | rg pattern1 | rg pattern2`.

Single-query definition search tries these stages in order:

1. Matching declarations.
2. Ordinary exact matches, with a notice that no matching declarations were found.
3. Fuzzy declarations, labeled "Maybe you meant these definitions".
4. Fuzzy ordinary matches, labeled "Maybe you meant these other matches".
5. If all four stages found nothing, suggest files from a broader search. Exclusions remain active. Filename-only suggestions are labeled as unverified.

Exact stages advance only after a complete search returns no matches. Each fuzzy stage has a two-second budget and can advance with zero matches before scanning the full index. Cursors preserve the stage, and a stage that returned matches never broadens when pagination ends. The first four stages keep the original file constraints; the final suggestions can come from elsewhere in the indexed project and include a notice. The multi-pattern tools accept the same flag but use only the first two stages; their patterns remain literal.

On each page, files that declare the query as a whole name come first, and that declaration leads its file. `Value` lists `enum Value` before `ArgValueCompletion` and `DebuggableValue(pub Value)`. MCP confirms the declared name with the definition classifier; Pi approximates it. This ordering does not add a search.

MCP's broader suggestions can include up to eight matching source lines. MCP tries partial module names before searching the whole index. Pi returns suggested filenames.

### What changes

- Frecency memory. Files you actually open rank higher next time. Warm-up from git touch history runs automatically.
- Definition-first hinting. Lines that look like code definitions are classified on the Rust side, no regex overhead in your prompt.
- Smart-case with auto-fuzzy fallback. `IsOffTheRecord` finds snake_case variants; zero-match queries retry as fuzzy and surface the best approximate hits.
- Git-aware annotations. Modified, untracked, and staged files are tagged so the agent reaches for what you are actively changing.

Source: [`crates/fff-mcp/`](./crates/fff-mcp/).

</details>

The MCP server keeps the file and content indexes available across agent tool calls.

<details id="pi-extension">
<summary>
<h2>Pi agent extension</h2>
</summary>

### Install

```bash
pi install npm:@ff-labs/pi-fff
```

### Modes

Three operating modes, switchable at runtime with `/fff-mode`:

| Mode                     | What it does                                                                      |
| ------------------------ | --------------------------------------------------------------------------------- |
| `tools-and-ui` (default) | Adds `ffgrep` and `fffind` tools, replaces `@`-mention autocomplete with FFF.     |
| `tools-only`             | Only tool injection. Keeps pi's native editor autocomplete.                       |
| `override`               | Replaces pi's built-in `grep`, `find`, and `multi_grep` with FFF implementations. |

Env vars: `PI_FFF_MODE`, `FFF_FRECENCY_DB`, `FFF_HISTORY_DB`. Flags: `--fff-mode`, `--fff-frecency-db`, `--fff-history-db`. The databases default to your existing fff.nvim ones when present, otherwise `~/.pi/agent/fff/`.

### Agent-facing tools

- `ffgrep`. Content search. Accepts `path`, `exclude` (comma, space, or array; leading `!` optional), `caseSensitive`, `context`, and cursor pagination. Auto-detects regex, falls back to fuzzy on zero exact matches, rejects `.*`-style wildcard-only patterns up front.
- `fffind`. Path and filename search. Matches the whole repo-relative path, not just the filename. Frecency-aware. The weak-match detector flags scattered fuzzy noise before it floods the agent's context.

Set `definitions_only: true` on `ffgrep` to try declarations first, then exact references, fuzzy declarations, and fuzzy references. Each fallback includes a notice. See the [extension documentation](packages/pi-fff/README.md) for pagination and multi-pattern behavior.

### Commands

- `/fff-mode [tools-and-ui | tools-only | override]`. Show or switch the mode.
- `/fff-health`. Picker, frecency, and git integration status.
- `/fff-rescan`. Force a rescan.

Source: [`packages/pi-fff/`](./packages/pi-fff/).

</details>

The Pi extension swaps pi's native tools for FFF implementations and feeds the interactive editor's `@`-mention autocomplete from the frecency-ranked index.

<details id="neovim-plugin">
<summary>
<h2>fff.nvim</h2>
</summary>

Demo on the Linux kernel repo (100k files, 8GB):

https://github.com/user-attachments/assets/5d0e1ce9-642c-4c44-aa88-01b05bb86abb

### Installation

#### lazy.nvim

```lua
-- Package name changed from `fff.nvim` to `fff`. If you installed fff.nvim before, clean with `:Lazy clean`
{
  'dmtrKovalenko/fff',
  build = function()
    -- downloads a prebuilt binary or falls back to cargo build
    require("fff.download").download_or_build_binary()
  end,
  -- for nixos:
  -- build = "nix run .#release",
  opts = {
    debug = {
      enabled = true,
      show_scores = true,
    },
  },
  lazy = false, -- the plugin lazy-initialises itself
  keys = {
    { "ff", function() require('fff').find_files() end, desc = 'FFFind files' },
    { "fg", function() require('fff').live_grep() end, desc = 'LiFFFe grep' },
    { "fz",
      function() require('fff').live_grep({ grep = { modes = { 'fuzzy', 'plain' } } }) end,
      desc = 'Live fffuzy grep',
    },
    { "fw",
      function() require('fff').live_grep_under_cursor() end,
      mode = { 'n', 'x' },
      desc = 'Search current word / selection',
    },
  },
}
```

#### vim.pack

```lua
-- Package name changed from `fff.nvim` to `fff`. If you installed fff.nvim before, clean with `:packdel fff.nvim`
vim.pack.add({ 'https://github.com/dmtrKovalenko/fff' })

vim.api.nvim_create_autocmd('PackChanged', {
  callback = function(ev)
    local name, kind = ev.data.spec.name, ev.data.kind
    if name == 'fff' and (kind == 'install' or kind == 'update') then
      if not ev.data.active then vim.cmd.packadd('fff') end
      require('fff.download').download_or_build_binary()
    end
  end,
})

vim.g.fff = {
  lazy_sync = true,
  debug = { enabled = true, show_scores = true },
}

vim.keymap.set('n', 'ff', function() require('fff').find_files() end, { desc = 'FFFind files' })
```

### Public API

```lua
require('fff').find_files()                        -- find files in current repo
require('fff').live_grep()                         -- live content grep
require('fff').live_grep_under_cursor()            -- grep <cword> in normal, selection in visual
require('fff').scan_files()                        -- force rescan
require('fff').refresh_git_status()                -- refresh git status
require('fff').find_files_in_dir(path)             -- find in a specific dir
require('fff').change_indexing_directory(new_path) -- change root

-- Programmatic search (no UI). Useful for plugin integrations.
require('fff').file_search(query, opts)            -- fuzzy search files / dirs / mixed
require('fff').content_search(query, opts)         -- programmatic grep
```

#### `file_search(query, opts)`

Returns a structured result `{ items, scores, total_matched, total_files?, total_dirs?, location? }`. Each item has a `type` field (`"file"` or `"directory"`) and `name` / `relative_path`. File items also expose `size`, `modified`, `git_status`, `is_binary`, and frecency scores.

```lua
local r = require('fff').file_search('button', {
  mode             = 'mixed',  -- 'files' (default) | 'directories' | 'mixed'
  max_results      = 50,
  page             = 0,        -- 0-based pagination
  current_file     = nil,      -- path to deprioritize for distance scoring
  max_threads      = 4,
  cwd              = nil,      -- switch indexed root if different (see below)
  wait_for_index_ms = nil,     -- override the default scan wait timeout
})
for _, item in ipairs(r.items) do
  print(item.type, item.relative_path)
end
```

#### `content_search(query, opts)`

Returns a `GrepResult` `{ items, total_matched, total_files_searched, total_files, filtered_file_count, next_file_offset, regex_fallback_error? }`. Each match item has `relative_path`, `name`, `line_number`, `col`, `line_content`, `match_ranges`, plus the same file metadata as `file_search`.

```lua
local r = require('fff').content_search('TODO', {
  mode                  = 'plain',  -- 'plain' (default) | 'regex' | 'fuzzy'
  max_file_size         = 10 * 1024 * 1024,
  max_matches_per_file  = 100,
  smart_case            = true,
  casing             = nil,      -- 'smart' | 'sensitive' | 'insensitive'; overrides smart_case
  page_size             = 50,
  file_offset           = 0,
  time_budget_ms        = 0,
  enforce_time_budget   = false,    -- also bound zero-match searches
  trim_whitespace       = false,
  classify_definitions  = nil,      -- off unless grep.classify_definitions is set in your config
  cwd                   = nil,      -- switch indexed root if different
  wait_for_index_ms     = nil,      -- override the default scan wait timeout
})
for _, m in ipairs(r.items) do
  print(string.format('%s:%d %s', m.relative_path, m.line_number, m.line_content))
end
```

Both functions accept the same constraint syntax as the UI pickers (e.g. `git:modified`, `*.rs`, `!test/`, glob patterns).

#### `cwd` and indexing

Both `file_search` and `content_search` honour an optional `cwd` field. The first call to either function lazily initialises the picker at `config.base_path` (your Neovim cwd by default).

- If `cwd` matches the currently indexed root, the call returns immediately against the existing index.
- If `cwd` differs, the picker is re-indexed at the new root and the call **blocks** (default up to 10 s) until the new picker is installed and its initial scan completes — so callers always get results from the right tree.
- If the index is still warming up after a `change_indexing_directory`, you can pass `wait_for_index_ms = N` to block for up to `N` ms regardless of whether `cwd` triggered the swap. Pass `0` to skip waiting entirely (useful for fire-and-forget calls where partial results are acceptable).
- Invalid or non-existent `cwd` paths return an empty result and emit an error via `vim.notify`.
- A `cwd` inside a linked git worktree shares frecency and query history with the main checkout, so new worktrees don't start cold.

### Persisting index

Add this to your Neovim config before FFF initializes. The first session scans
the working directory. On exit, FFF atomically replaces the project's saved
index with the completed base scan. Later sessions load it from disk.

```lua
local root = vim.fn.getcwd()
local dir = vim.fn.stdpath('cache') .. '/fff/indexes'
local index = dir .. '/' .. vim.fn.sha256(root) .. '.fff'
vim.fn.mkdir(dir, 'p')

local config = vim.g.fff or {}
config.base_path = root
config.mapped_index = vim.fn.filereadable(index) == 1 and index or nil
vim.g.fff = config

vim.api.nvim_create_autocmd('VimLeavePre', {
  group = vim.api.nvim_create_augroup('FFFSaveIndex', { clear = true }),
  callback = function()
    local fff = package.loaded['fff.fuzzy']
    if not fff or require('fff.conf').get().base_path ~= root then return end
    local ok, progress = pcall(fff.get_scan_progress)
    if not ok or progress.is_scanning then return end

    local saved, err = pcall(require('fff').save_index, index)
    if not saved then vim.notify(tostring(err), vim.log.levels.WARN) end
  end,
})
```

If FFF rejects the saved index, it reports the error and scans the directory.
Mapped mode uses a fixed file list and disables the watcher. Saving the base
scan excludes session changes. To pick up new or removed files, delete the
project's `.fff` file after quitting Neovim and reopen the project. Rebuild
the index the same way after changing FFF builds. Only load snapshots you trust.

### Autocmds

The picker fires `User` autocmds when it opens and closes. `FFFOpen` runs with the prompt window focused, `FFFClose` runs after every picker window is gone — so hide global UI, not window-local options of the picker itself:

```lua
vim.api.nvim_create_autocmd('User', {
  pattern = { 'FFFOpen', 'FFFClose' },
  callback = function(ev) vim.o.showtabline = ev.match == 'FFFOpen' and 0 or 2 end,
})
```

### Commands

- `:FFFScan`. Rescan files.
- `:FFFRefreshGit`. Refresh git status.
- `:FFFClearCache [all|frecency|files]`. Clear caches.
- `:FFFHealth`. Health check.
- `:FFFDebug [on|off|toggle]`. Toggle the scoring display.
- `:FFFOpenLog`. Open `~/.local/state/nvim/log/fff.log`.

### Configuration

Defaults are sensible. Override only what you care about.

```lua
require('fff').setup({
  base_path = vim.fn.getcwd(),
  mapped_index = nil, -- optional saved .fff index for this directory
  prompt = '🪿 ',
  title = 'FFFiles',
  max_results = 100,
  max_threads = 4,
  lazy_sync = true,
  prompt_vim_mode = false,
  wrap_around = false, -- true to wrap the cursor around when moving past the first/last item
  follow_symlinks = false,
  -- Allow indexing the user's $HOME directory. Enabled by default.
  -- Disable if you strictly sure you don't want this, as it makes whole fff error hard
  enable_home_dir_scanning = true,
  -- Allow indexing a filesystem root (e.g. `/`, `C:\`). Disabled by default
  enable_fs_root_scanning = false,
  layout = {
    height = 0.8,
    width = 0.8,
    prompt_position = 'bottom',   -- or 'top'
    preview_position = 'right',   -- 'left' | 'right' | 'top' | 'bottom'
    preview_size = 0.5,
    -- Border style for the picker windows. Leave unset (nil) to follow the
    -- global `vim.o.winborder`; set it to override fff's borders independently.
    border = nil, -- 'single' | 'double' | 'rounded' | 'solid' | 'shadow' | 'none'
    -- border = {
    --   { ' ', ' ', ' ', ' ', ' ', ' ', ' ', ' ' },
    --   { ' ', ' ', ' ', ' ', ' ' },
    -- },

    flex = { size = 130, wrap = 'top' },
    min_list_height = 10, --  do not display anything except the list below this threshold
    show_scrollbar = true,
    show_file_count = true, -- false hides the matched/total file count next to the prompt
    title_position = 'left', -- 'left' | 'center' | 'right'
    filename_position = 'left', -- preview title (file path) alignment: 'left' | 'center' | 'right'
    path_shorten_strategy = 'middle', -- 'middle' | 'middle_number' | 'end' | 'start'
    -- 'center' | 'top' | 'bottom' | 'left' | 'right' | 'top_left' | 'top_right' | 'bottom_left' | 'bottom_right'
    anchor = 'center',
    show_path_first = false, -- true renders results as `path/to/file` instead of `file path/to`
  },
  -- find_files specific rendering
  file_picker = {
    current_file_label = '(current)', -- virtual text marking the buffer the picker was opened from
    fuzzy_query_highlighting = false, -- true to highlight fuzzy query matches, not just the literal query
  },
  preview = {
    enabled = true,
    max_size = 10 * 1024 * 1024,
    chunk_size = 8192,
    binary_file_threshold = 1024,
    imagemagick_info_format_str = '%m: %wx%h, %[colorspace], %q-bit',
    line_numbers = false,
    cursorlineopt = 'both',
    wrap_lines = false,
    filetypes = {
      svg = { wrap_lines = true },
      markdown = { wrap_lines = true },
      text = { wrap_lines = true },
    },
  },
  keymaps = {
    close = '<Esc>',
    select = '<CR>',
    select_split = '<C-s>',
    select_vsplit = '<C-v>',
    select_tab = '<C-t>',
    move_up = { '<Up>', '<C-p>' },
    move_down = { '<Down>', '<C-n>' },
    preview_scroll_up = '<C-u>',
    preview_scroll_down = '<C-d>',
    toggle_debug = '<F2>',
    cycle_grep_modes = '<S-Tab>',
    insert_newline_escape = '<C-CR>',
    -- grep mode only: jump cursor to first match of next/prev file group
    grep_jump_to_next_file = { '<C-A-n>', '<A-Down>' },
    grep_jump_to_prev_file = { '<C-A-p>', '<A-Up>' },
    cycle_previous_query = '<C-Up>',
    cycle_forward_query = '<C-Down>',
    -- unbound by default, wipes the whole input line
    -- clear_query = '<C-u>', -- overrides preview_scroll_up in insert mode
    toggle_select = '<Tab>',
    send_to_quickfix = '<C-q>',
    focus_list = '<leader>l',
    focus_preview = '<leader>p',
  },
  -- extra keymaps for the picker input, keyed by mode, applied over the built-ins
  mappings = {
    -- i = { ['<A-BS>'] = function() vim.api.nvim_input('<C-w>') end },
  },
  frecency = {
    enabled = true,
    db_path = vim.fn.stdpath('cache') .. '/fff_nvim',
  },
  history = {
    enabled = true,
    db_path = vim.fn.stdpath('data') .. '/fff_queries',
    min_combo_count = 3,
    combo_boost_score_multiplier = 100,
  },
  git = {
    status_text_color = false, -- true to color filenames by git status
    -- 'while_open' pauses git status while the picker is closed and refreshes it on open,
    -- 'always' tracks every change in the background, 'manual' updates only on :FFFRefreshGit
    status_updates = 'while_open',
    -- files that participated in the last N configured commits will get scoring bonus
    recency = {
      enabled = true, -- boost files from recent commits of the current branch
      max_commits = 10, -- analyze the last N branch-specific commits
      max_files_per_commit = 50, -- skip bulk commits touching more files than this
    },
  },
  select = {
    -- Return winid to open the chosen file in, or nil to open in the original window
    select_window = function(current_buf, action) --[[ default impl ]] end,
  },
  grep = {
    max_file_size = 10 * 1024 * 1024,
    max_matches_per_file = 100,
    smart_case = true,
    casing = nil, -- 'smart' | 'sensitive' | 'insensitive'; overrides smart_case when set
    time_budget_ms = 150,
    enforce_time_budget = false, -- apply time_budget_ms even before anything matched (off = zero-match queries scan everything)
    modes = { 'plain', 'regex', 'fuzzy', 'definition_only' },
    trim_whitespace = false,
    classify_definitions = true, -- show matching definitions first within each page
    enable_filename_constraint = false, -- treat filename-like tokens (e.g. `score.rs`) in a grep query as a file-path filter scoping the search; off = searched as literal text
    location_format = ':%d:%d', -- printf format for line:col prefix in grep results, e.g. ':%d' for line-only
  },
  suggestions = {
    enabled = true, -- when a query has no results, look them up in the other mode (files <-> grep) and show as a hint
    grep_time_budget_ms = 50, -- hard cap for the grep hint in file mode; it is skipped until content indexing finishes
  },
  debug = {
    enabled = false, -- show the file info panel next to the preview
    show_scores = false, -- inline scores in the file list
    -- Per-section toggles for the file info panel. Accepts a boolean shorthand
    -- (`show_file_info = true|false`) to flip everything at once. The panel
    -- adapts to width: narrow renders sections vertically, wide renders them
    -- as a two-column grid. Disable a section to also shrink the panel.
    show_file_info = {
      file_info = true, -- size, type, git status, frecency
      score_breakdown = true, -- total + match type, bonuses, modifiers, penalty
      -- modified + accessed timestamps; pass a table to hide individual rows:
      --   timings = { modified = false, accessed = true }
      timings = true,
      full_path = true, -- relative path at the bottom (wraps if too long)
    },
  },
  logging = {
    enabled = true,
    -- logs will be written in a parent directory of this file path in files like
    -- `<stem>+<UTC-timestamp>+<pid>.<ext>`. Run :FFFOpenLog to open current one
    log_file = vim.fn.stdpath('log') .. '/fff.log',
    log_level = 'info',
    retain_runs = 20,
  },
})
```

### Live grep modes

`<S-Tab>` cycles between `plain`, `regex`, `fuzzy`, and `definition_only`. The list is configurable via `grep.modes`, and single-mode setups hide the indicator entirely. `definition_only` uses plain substring matching and returns only matched declarations, regardless of `grep.classify_definitions`. Its status label uses `hl.grep_definition_active` (default: `DiagnosticOk`). `regex` matches stay within one line unless the pattern contains `\n`.

`grep.classify_definitions` shows matching definition lines first within each page, grouped under their file names. Each page uses one ordinary grep search; classification does not scan ahead for definitions or search the files again for usages. It defaults to `true`. Set it to `false` to keep file order without definition grouping. It also accepts the strings `'classify'`, `'definition_only'`, and `'usage_only'`. A **Definitions** divider separates the sections when both are on the same page. With a bottom prompt, the order reverses so definitions stay nearest the prompt. Files with both kinds of matches appear in both sections, with each match shown once.

Definition filtering occurs before page and per-file result limits. A timed-out page can be empty; move down (top prompt) or up (bottom prompt) to continue searching. Context lines can still contain ordinary code.

Definition classification accepts source lines up to 256 bytes, including indentation and excluding line endings. Longer lines stay ordinary matches and are excluded from `definition_only`. The limit uses the original source bytes, regardless of display truncation or whitespace trimming. For multiline regex matches, it applies to the first physical line.

Supported language families are Rust, Python, Go, JavaScript/TypeScript, Lua, C/C++/Objective-C, Java/C#/Dart/Groovy, Kotlin, Scala, Swift, Elixir, Zig, PHP, shell, and OCaml/ReScript/F#. The byte-keyword rules in [`definition/languages.rs`](crates/fff-core/src/definition/languages.rs) compile into per-language checkers. Each checker has fixed grammar constants and returns a boolean without a runtime rule dispatcher. Language detection checks at most the last eight filename bytes against a compile-time suffix table. Unknown extensions and extensionless filenames are not classified. `definition_only` excludes them before sorting, pagination, or content reads, and preserves explicit file constraints on empty results.

Identifier scanning uses compile-time byte tables for short tokens, then checks 16 bytes at a time with NEON on little-endian ARM64 or SSE2 on x86-64. Other targets use the scalar table. Loads stay within the source slice, including the final partial block. The parser uses `memchr` for quotes and bracket groups and does not allocate.

Files are flagged during scanning. A Rust byte parser uses SIMD-backed delimiter searches on matched lines before pagination, including common modifiers, methods, and function assignments. Matches must overlap the declared name: `user_file` recognizes `fn user_file`, `mod user_file`, `fn user_file_test`, and `fn test_user_file`, but not `fn other(value: user_file)`. Implementation and extension blocks stay with ordinary matches. In fuzzy mode, every matched character must fall inside the declared name; matches spread across the name and its arguments, receiver, or return type are ordinary matches. Classification adds no file reads or heap allocations. This is a line heuristic; multiline declarations and surrounding comment or string context can be missed.

Per-call override:

```lua
require('fff').live_grep({ grep = { modes = { 'fuzzy', 'plain' } } })
require('fff').live_grep({ query = 'search term' }) -- pre-fill
require('fff').live_grep({ query = 'user_file', grep = { modes = { 'definition_only' } } })
local page = require('fff').content_search('user_file', { mode = 'definition_only' })
```

### Constraints

Both find and grep accept these tokens to refine a query:

- `git:modified`. One of `modified`, `staged`, `deleted`, `renamed`, `untracked`, `ignored`.
- `test/`. Any deeply nested children of `test/`.
- `!something`, `!test/`, `!git:modified`. Exclusion. Text exclusions need at least 3 alphanumeric-containing characters, so operators like `!=` or `!==` work.
- `./**/*.{rs,lua}`. Any valid glob, powered by [zlob](https://github.com/dmtrKovalenko/zlob).

Grep-only:

- `*.md`, `*.{c,h}`. Extension filter.
- `src/main.rs`. Grep inside a single file.

Mix freely: `git:modified src/**/*.rs !src/**/mod.rs user controller`.

### Open in invoking window

By default fff.nvim will try to open a file in the most suitable window, so any non-file buffers are not affected. You can customize or disable this by providing:

```lua
require('fff').setup({
  select = {
    select_window = function(_current_buf, _action) return nil end,
  },
})
```

Caveat: the chosen file replaces the buffer in the invoking window even if it's a non-modifiable / special buftype. `winfixbuf` windows still fall back to `:split` to avoid `E1513`.

### Multi-select and quickfix

- `<Tab>`. Toggle selection (shows a thick `▊` in the signcolumn).
- `<C-q>`. Send selected files to the quickfix list and close the picker.

### Git status highlighting

The Neovim binary uses gitoxide for Git status, repository discovery, ignore rules, and commit history. The Rust SDK defaults to libgit2.

To build Neovim with libgit2 alone, run `make build-nvim NVIM_FEATURES=zlob,libgit2`. A single-backend build selects its backend at compile time. To include both backends, use `NVIM_FEATURES=zlob,gitoxide,libgit2`. A dual-backend build defaults to gitoxide. If a repository-wide status scan fails, this build uses libgit2 for that scan and subsequent repository-wide scans in the process. In that build, set `FFF_SCM_BACKEND=libgit2` before launching Neovim to select libgit2 explicitly.

On Windows, close Neovim after a local build. If a downloaded `target/release/libfff_nvim.dll` exists, replace it with the newly built `target/release/fff_nvim.dll`. Restart Neovim and run `:FFFHealth` to check the active backend.

Sign-column indicators are on by default. To color filename text by git status, set `git.status_text_color = true` and adjust the `hl.git_*` groups. See `:help fff.nvim` for the full list.

### Float colors

The picker maps its float content to `NormalFloat` (via `hl.normal`) and the border to `FloatBorder`. Default `FloatBorder` links to `NormalFloat`, so border and content share a background out of the box and the picker reads as a single popup. Override `hl.normal = 'Normal'` to make the picker blend with the editor instead.

For finer control, set `hl.winhl` to override the per-window `winhighlight`. It accepts either a single string applied to every picker window, or a table with optional `prompt`, `list`, `preview`, and `file_info` keys. Missing keys fall back to the default built from `hl.normal`, `hl.border`, and `hl.title`.

```lua
-- Apply the same winhighlight to all picker windows
hl = { winhl = 'Normal:NormalFloat,FloatBorder:FloatBorder,FloatTitle:Title' }

-- Or override specific windows only
hl = {
  winhl = {
    prompt  = 'Normal:Pmenu,FloatBorder:FloatBorder',
    list    = 'Normal:NormalFloat,FloatBorder:FloatBorder',
    preview = 'Normal:NormalFloat,FloatBorder:FloatBorder',
  },
}
```

### File info panel

Enable with `debug.enabled = true`. The panel sits above the preview and shows
file metadata, score breakdown, timestamps and the full absolute path. It
adapts to the panel width: at narrow widths sections stack vertically (B2),
at wide widths sections render as a two-column grid (H2). Each section can be
disabled individually via `debug.show_file_info`.

Customise the panel via `hl`:

| key                     | default           | used for                           |
| ----------------------- | ----------------- | ---------------------------------- |
| `file_info_section`     | `Title`           | section header label               |
| `file_info_separator`   | `FloatBorder`     | dashes that act as section borders |
| `file_info_label`       | `Comment`         | row labels (Size, Type, Git, ...)  |
| `file_info_value`       | `Normal` fg       | plain values                       |
| `file_info_value_dim`   | `NonText`         | dim values, separators inside rows |
| `file_info_size`        | `Number`          | file size value                    |
| `file_info_type`        | `Type`            | filetype value                     |
| `file_info_path`        | `Directory`       | full path                          |
| `file_info_total_score` | bold + `Number`   | total score (bold)                 |
| `file_info_match_type`  | bold + `Special`  | match type (bold)                  |
| `file_info_score_pos`   | `DiagnosticOk`    | positive score components          |
| `file_info_score_neg`   | `DiagnosticError` | negative score components          |

### File filtering

FFF honours `.gitignore`. For picker-only ignores that do not touch Git, add a sibling `.ignore` file:

```gitignore
*.md
docs/archive/**/*.md
```

Run `:FFFScan` to force a rescan.

### Troubleshooting

- `:FFFHealth` verifies picker init, optional dependencies, and DB connectivity.
- `:FFFOpenLog` opens the current session's log file.
- Historical log files are stored near the main log file `<state>/log/fff+<UTC-timestamp>+<pid>.log` (up to 20 files)
- For a crash backtrace, run `lldb -- nvim` or `gdb -- nvim` and reproduce
- fff keeps its allocator off transparent huge pages to keep the index RSS low (~15-20% on large repos); set `MIMALLOC_ALLOW_LARGE_OS_PAGES=2` before starting Neovim to trade that memory back for a slightly faster initial index build

</details>

The best file search picker for neovim. Period. Faster and more intuitive queries, frecency ranking, definition classification and much more.

<details id="node-sdk">
<summary>
<h2>Node & Bun SDK</h2>
</summary>

```bash
npm install @ff-labs/fff-node
# or
bun add @ff-labs/fff-node
```

```ts
import { FileFinder } from "@ff-labs/fff-node";

const finder = FileFinder.create({ basePath: process.cwd(), aiMode: true });
if (!finder.ok) throw new Error(finder.error);
await finder.value.waitForScan(10_000);

const files = finder.value.fileSearch("incognito profile", { pageSize: 20 });
const hits = finder.value.grep("GetOffTheRecordProfile", {
  mode: "plain",
  smartCase: true,
  beforeContext: 1,
  afterContext: 1,
  classifyDefinitions: true,
});

// Run extremely fast glob matching which is significantly (10-100 times) faster than Bun's and Node implementation
const rustFiles = finder.value.glob("**/*.rs", { pageSize: 100 });

// Layer changes require the post-scan index to be ready.
const ready = await finder.value.waitForIndexReady(10_000);
if (!ready.ok) throw new Error(ready.error);
if (!ready.value) throw new Error("Indexing timed out");

// Attach an index previously saved from a different tree.
const layer = finder.value.loadLayer("/tmp/prebuilt.fff");
if (!layer.ok) throw new Error(layer.error);

finder.value.destroy();
```

Every method returns a `Result<T>` (`{ ok: true, value } | { ok: false, error }`). Full type reference: [`packages/fff-node/src/fff-api.ts`](./packages/fff-node/src/fff-api.ts).

Pass `extraIgnore` to apply `.gitignore` rules when the SDK builds and updates its index. The SDK interprets paths relative to `basePath` and applies these rules before on-disk ignore rules. A `!` prefix re-includes a path. Re-include any ignored parent directories too. The published native packages support this option through zlob.

```ts
FileFinder.create({ basePath: process.cwd(), extraIgnore: ["/generated/", "!/keep.log"] });
```

Set `disableGit: true` to skip Git discovery, status, ranking, and Git ignore rules. The scan includes hidden files and skips Git metadata under `.git`. Set `disableIgnoreFiles: true` to skip rules from `.ignore` files independently. Both options require zlob and work with `extraIgnore`.

### Definition modes

Each core grep call uses one `classify_definitions` mode. Rust stores it in `GrepSearchOptions` as `DefinitionMode`, defaulting to `Off`. The JavaScript SDKs expose the same setting as `classifyDefinitions`.

| Mode | Rust variant | C integer | Result |
| --- | --- | --- | --- |
| `off` | `Off` | `0` | All matches, without classification |
| `classify` | `Classify` | `1` | All matches, with definition labels |
| `definition_only` | `DefinitionOnly` | `2` | Only matches on declared names |
| `usage_only` | `UsageOnly` | `3` | Only other matches |

JavaScript also accepts the existing booleans: `false` means `off`, and `true` means `classify`. The SDK default is `off`. Use the same mode when continuing with a cursor. The C argument is a `uint8_t`, preserving the byte representation of existing boolean calls (`0` and `1`). Modes `2` and `3` require the updated native library; never send them to a library that still expects `bool`.

```typescript
finder.grep('AudioMap', { classifyDefinitions: 'definition_only' });
finder.multiGrep({ patterns: ['AudioMap', 'audio_map'], classifyDefinitions: 'definition_only' });
```

SDK definition filtering occurs before page and per-file result limits. `definition_only` retains file constraints when no matches exist. `usage_only` keeps the file-path and literal retries of ordinary grep. Cursors resume at the next file; page size is a soft limit because the current file is returned together. Repeat the same query, mode, and constraints for each page. A timed-out page can be empty with a continuation cursor. Context lines can still contain ordinary code.

</details>

TypeScript wrapper over the C library for nodejs and bun. Build custom agent tools, CLIs, or IDE integrations on top of FFF.

<details id="rust-crate">
<summary>
<h2>Rust crate</h2>
</summary>

### Add the dependency

FFF is written in Rust, so this is the lowest-overhead way to use it.

```toml
[dependencies]
fff-search = "0.6"
```

Full API documentation: [docs.rs/fff-search](https://docs.rs/fff-search/latest/fff_search/).

</details>

Native rust crate that is performing all the search. Stable and well documented.

<details id="c-library">
<summary>
<h2>C library</h2>
</summary>

### Build

Building and installing the C library requires [cargo-c](https://crates.io/crates/cargo-c):

```bash
cargo install cargo-c
```

```bash
# Builds the C library, header, and pkg-config file:
make build-c-lib

# or directly with cargo-c:
cargo cbuild -p fff-c --release --no-default-features --features zlob
```

> The `zlob` feature (requires the [Zig](https://ziglang.org) toolchain) switches both
> glob matching **and** filesystem traversal to [zlob](https://github.com/dmtrKovalenko/zlob)'s
> native parallel walker. Without it, the default build uses the pure-Rust
> [`ignore`](https://crates.io/crates/ignore) (ripgrep) walker and `globset`.

The output includes dynamic libraries (`libfff_c.so` / `libfff_c.dylib` / `fff_c.dll`) and a static library (`libfff_c.a` / `fff_c.lib`). The header lives at [`crates/fff-c/include/fff.h`](./crates/fff-c/include/fff.h).

Prebuilt binaries for every version, including every commit on main, are on the [releases page](https://github.com/dmtrKovalenko/fff/releases). The same binaries also ship inside the `@ff-labs/fff-bin-*` npm packages.

### Install

Then install via `make install`:

```bash
# System-wide (needs sudo):
sudo make install

# User-local, no sudo:
make install PREFIX=$HOME/.local

# Staged install for packagers:
make install DESTDIR=/tmp/pkgroot PREFIX=/usr
```

Or directly with `cargo-c`:

```bash
cargo cinstall -p fff-c --release --no-default-features --features zlob --prefix=/usr/local
```

Installs `libfff_c.{so,dylib}` and `libfff_c.a` into `$(PREFIX)/lib` on Unix. On Windows, it installs `fff_c.dll` into `$(BINDIR)` and `fff_c.lib` into `$(PREFIX)/lib`. It also installs the header into `$(PREFIX)/include/fff.h` and `fff_c.pc` into `$(PKGCONFIGDIR)`. Remove with `make uninstall`, which honours the same `PREFIX` and `DESTDIR`.

Link against it after install:

```bash
# Using pkg-config:
cc my_app.c $(pkg-config --cflags --libs fff_c) -o my_app

# Or directly:
cc my_app.c -lfff_c -o my_app
```

Ensure `$(PREFIX)/lib` is on your runtime library search path (`LD_LIBRARY_PATH` on Linux, `DYLD_LIBRARY_PATH` on macOS, or an entry in `/etc/ld.so.conf.d/`).

### Minimal example

```c
#include <fff.h>
#include <stdio.h>

int main(void) {
    FffResult *res = fff_create_instance(
        ".",        // base_path
        "",         // frecency_db_path (empty = default)
        "",         // history_db_path
        false,      // use_unsafe_no_lock
        true,       // enable_mmap_cache
        true,       // enable_content_indexing
        true,       // watch
        false       // ai_mode
    );
    if (!res->success) {
        fprintf(stderr, "init failed: %s\n", res->error);
        fff_free_result(res);
        return 1;
    }
    void *handle = res->handle;
    fff_free_result(res);

    // Search
    FffResult *search = fff_search(handle, "main.rs", "", 0, 0, 20, 100, 3);
    // ... read FffSearchResult from search->handle, then fff_free_search_result()

    fff_destroy(handle);
    return 0;
}
```

### Versioned options struct (preferred)

For instance creation use [`FffCreateOptions`](./crates/fff-c/include/fff.h) — a
versioned struct that evolves without ABI breaks. C99 designated
initializers keep call sites readable and zero-init unspecified fields:

```c
FffResult *res = fff_create_instance_with(&(FffCreateOptions){
    .version = FFF_CREATE_OPTIONS_VERSION,
    .base_path = "/path/to/repo",
    .ai_mode = true,
    .watch = true,
    .enable_fs_root_scanning = false,   // off by default
    .enable_home_dir_scanning = false,  // off by default
});
```

### Glob-only search

`fff_glob` filters indexed files by a single glob pattern, ranks by frecency,
paginates — bypasses the regular query parser entirely. Use this when you
already have a literal glob (`*.rs`, `**/*.test.ts`, `src/**`) and don't want
fuzzy matching layered on top.

```c
FffResult *res = fff_glob(handle, "**/*.rs", "", 0, 0, 100);
// FffSearchResult in res->handle, free with fff_free_search_result.
```

### Index layers

Save a scan with `fff_layer_save` (layer 0). Attach a saved file with
`fff_layer_load` or `fff_layer_map`. Layers 2 and 3 are immutable snapshots.
Layer 1 holds new paths. Existing paths take precedence on import.
Use `fff_base_load` to replace the base scan and `fff_wait_for_scan` before searching.

### Open a saved directory index

Save the base scan outside the indexed tree. Snapshots store relative paths,
so open them with the same project root. For Neovim, see [Persisting index](#persisting-index).

Node and Bun can open the same file and search immediately.

```ts
// In a normal finder, after waitForIndexReady(), call finder.saveLayer(0, indexPath).
const result = FileFinder.openMapped("/path/to/project", indexPath);
if (!result.ok) throw new Error(result.error);
try {
  console.log(result.value.fileSearch("src/main"));
} finally {
  result.value.destroy();
}
```

Only map an intact snapshot saved by this build on the same platform. FFF checks the
archive structure but trusts the path records. Corrupt records can crash the process.
The mapped finder uses the saved file list without walking or watching the directory.
Grep reads current file contents under the supplied root. To add a mapped overlay to
a running Node or Bun finder, use `finder.mapLayer(indexPath)`. The C equivalents
are `fff_open_mapped_index` and `fff_layer_map`. Rust callers can pass
`LayerSnapshot::map` to `import_base` or `import_layer`.

The chunked paths and their index table are file-backed. Each finder owns its mutable
file and directory metadata. Publish changes with `saveLayer`,
`save_index`, or atomic rename. Writing to or truncating a mapped file can crash the process.
An open finder keeps its original snapshot after replacement. Mapped indices require a
little-endian host.

### Notes

- Every function returning `FffResult*` allocates with Rust's `Box`. Free with `fff_free_result`, do not use malloc's free
- Payloads (search results, grep results, scan progress) have their own dedicated free functions listed in the header.
- C strings returned in the `handle` field (e.g. from `fff_get_base_path`) are freed with `fff_free_string`.

Source: [`crates/fff-c/`](./crates/fff-c/).

</details>

Stable C ABI. Bind from C/C++, Zig, Go via cgo, Python via ctypes, or anything with C FFI.

<details id="python-bindings">
<summary>
<h2>Python bindings</h2>
</summary>

### Install

```bash
pip install fff-search
```

Or build and install from source:

```bash
cd packages/fff-python
uv sync --all-extras
uv run maturin develop --release
```

### Basic usage

```python
from fff import FileFinder

with FileFinder("/path/to/project", watch=False) as finder:
    finder.wait_for_scan_blocking(timeout_ms=5000)

    result = finder.search("main")
    for item, score in zip(result.items, result.scores):
        print(f"{item.relative_path}: {score.total}")

    hits = finder.grep("class Profile", mode="plain", before_context=1, after_context=1)
```

### Async usage

`wait_for_scan` is a coroutine that polls scan status and yields to the event
loop, so it never blocks other tasks. Use `wait_for_scan_blocking` from
synchronous code.

```python
import asyncio
from fff import FileFinder

async def main():
    with FileFinder("/path/to/project", watch=False) as finder:
        await finder.wait_for_scan(timeout_ms=5000)
        result = finder.search("main")
        print(result)

asyncio.run(main())
```

### What you get

- `search`, `glob`, `directory_search`, `mixed_search` — frecency-ranked fuzzy file/dir search
- `grep` / `multi_grep` — plain, regex, or fuzzy content search with context lines and cursor pagination
- `track_query` / `get_historical_query` — optional frecency and query-history databases
- `reindex`, `refresh_git_status`, `scan_progress`, `health_check` — lifecycle and diagnostics

Typed result objects (`FileItem`, `Score`, `GrepMatch`, …) with `py.typed`
stubs included. Ships as an `abi3` wheel compatible with Python 3.10+.

Source: [`packages/fff-python/`](./packages/fff-python/).

</details>

Native Python bindings built with PyO3. Use them for notebooks, agent scripts, or any Python tool that needs fast file search.

---

## What is FFF and why use it over ripgrep or fzf?

FFF is a file search library, not a CLI. Ripgrep and fzf are great tools, but they are command-line programs: every call forks a new process, re-reads `.gitignore`, re-stats directories, and rebuilds whatever state it needs in memory before it can answer. That is fine when you grep once from a shell. It is bad when an editor or an AI agent wants to run hundreds of searches per session.

FFF keeps the index and the file cache resident in one long-lived process and exposes the same Rust core through four thin layers: a native crate (`fff-search`), a C library (`libfff_c`), a Node/Bun SDK (`@ff-labs/fff-node`), and an MCP server. You call `FileFinder.create()` once, then every subsequent search hits warm memory. On a 500k-file Chromium checkout, that is the difference between 3-9 **SECONDS** per ripgrep spawn and sub-10 ms per FFF query.

Algorithm for fuzzy matching is much more comprehensive than fzf's algorithm. It is **typo-resistant** and we provide a query language with additional constraint parsing for prefiltering e.g. "\*.rs !test/ shcema" is a perfectly valid query for fff, but fzf wouldn't find anything even for a single typo in "shcema".

### Why a programmatic API matters

- No process spawn. Every call stays in-process and avoids the fork, exec, argv parsing, and stdout pipe setup that dominates short `rg` invocations.
- One FS walk, metadata collection, and parse of `.gitignore`. The ignore walker runs once at scan time and the result is reused for every search.
- Results come back as typed objects, not text you have to re-parse. The SDK gives you `{ relativePath, lineNumber, lineContent, gitStatus, totalFrecencyScore, isDefinition, ... }` directly.
- Cursor pagination that survives across calls. Ripgrep has no concept of "page 2 of these matches"; FFF does.
- A long-lived process opens up optimisations that a one-shot CLI cannot apply: warm caches, incremental re-indexing, cross-query frecency, and shared SIMD state.

### What the core actually does

- **Frecency-ranked fuzzy matching.** Every indexed file carries an access score and a modification score. Searches rank files you have opened recently and frequently above cold results. This is the same idea as VS Code's recently-opened list, but applied to every search result, not just a sidebar.
- **Git worktree aware.** A linked worktree starts with the main checkout's frecency, query history and combo boosts instead of an empty history. Files opened in a worktree also feed the main checkout's history, and they count double in the worktree where you opened them. The shared path is cached during scanning; history reads reuse database transactions.
- **Typo-resistant matching for both paths and content.** Smith-Waterman fuzzy scoring is available on the grep path; path search uses SIMD-accelerated fuzzy matching (via the [`frizbee`](https://github.com/saghen/frizbee)-derived core) that survives dropped characters and reorderings.
- **Content grep with three modes.** Plain literal (SIMD memmem), regex (the Rust `regex` crate), and fuzzy (Smith-Waterman per line). Auto-detects which mode to use from the pattern, falls back to fuzzy when a plain search returns zero hits.
- **Multi-pattern OR search.** SIMD Aho-Corasick for "find any of these 20 identifiers at once", which is faster than regex alternation and a lot faster than 20 separate ripgrep runs.
- **Background file watcher.** The index updates as files change. You never pay for a rescan on the hot path.
- **Git status awareness.** Modified, staged, untracked, and ignored states are cached and returned with every result, so callers can sort or filter them without shelling out to git. The watcher reads status through the configured Git backend.
- **Definition classifier.** A byte-level scanner on the Rust side checks whether the query matches the declared name in a `struct`, `fn`, `class`, `def`, or another supported declaration.

### Performance choices that matter

- Efficient memory allocator and memory allocation strategy (see next paragraph). By default we use `mimaloc`
- Parallel multi thread search pipeline that is not contaganted by the orchistration logic
- SIMD first algorithms for everything. Efficinet & non-allocating sorting.
- Platform specific optimizations for FS ([getdents64](https://linux.die.net/man/2/getdents64), NTFS api on windows and others)
- Lightweight on the flight content index for realtime even typo resistant grep
- Memory mapped content cache. We store some of the files in virtual memory (the amount is limited)
- Single contiguous arena storage of string chunks. Significantly reduces the amount of memory to work with and dramatically increases CPU cache hits.

### Memory allocation

Yes, fff fundamentally requires more memory than calling a single child process. That is the primary source of the speedup. In practice, alongside one of the most popular file search pickers for Neovim, [fff ends up using less RAM than a burst of ripgrep invocations](https://x.com/0xfflock/status/2041606853155811442).

FFF also keeps a content index, around 360 bytes per indexed file, so roughly 36 MB for a 100k-file repo. Not every file is indexed - binaries, oversized files, and anything not eligible for grep are skipped. If even that footprint is too much, the index can be backed by a memory-mapped file instead of anonymous RAM.

### What this means in practice

If you are building an agent, an IDE extension, a pre-commit check, or any long-running tool that searches the same repository many times, calling FFF as a library is dramatically cheaper than shelling out to ripgrep. The tradeoff is real memory: FFF keeps the index in RAM and warms the content cache. On a 14k-file repo that costs about 26 MB resident. On a 500k-file repo like Chromium, expect a few hundred MB. In exchange, every single search is enriched with git status, frecency ranking, file metadata, timestamps of last access and edit and so on.

If you are running one grep from a terminal, `rg` is still the right tool. If you run dozens of them inside the same process, FFF will pay for itself starting from the second call. If you work on AI agent fff will finish preparation work before your AI will have a chance to call it.

### How it compares

- **ripgrep**: FFF uses the same underlying regex engine and more advanced plain text matching algorithms. Stores content index and file tree. Main wins on repeated-search workloads. Loses on "grep once from bash and exit."
- **fzf**: FFF's path search is fuzzy like fzf, but it is also frecency-aware and git-aware, and ships a more typo-tolerant algorithm. fzf is a pure match-and-filter tool; FFF ranks results by how often you actually open them.
- **Telescope / fzf-lua / snacks.picker**: FFF ships its own Neovim picker with the same ranking the MCP server and SDK use. The picker is optional; the core is the same.
- **Tantivy or other full-text search engines**: different class of tool. Tantivy indexes documents for query-time scoring at scale. FFF is scoped to one repository and optimised for sub-10 ms response. It does not persist an inverted index on disk.

---

## Repository layout

- `crates/fff-search`, `crates/fff-grep`, `crates/fff-query-parser` - Rust core.
- `crates/fff-c` - C FFI used by every language binding.
- `crates/fff-nvim` - Lua/mlua bindings for the Neovim plugin.
- `crates/fff-mcp` - MCP server binary.
- `crates/fff-rg` - Standalone ripgrep CLI with optional live index sharing.
- `packages/fff-node` - Node.js SDK (`@ff-labs/fff-node`).
- `packages/fff-bun` - Bun SDK (`@ff-labs/fff-bun`).
- `packages/pi-fff` - pi extension (`@ff-labs/pi-fff`).
- `lua/` - Neovim-side plugin code.

## Contributing

Bug reports and pull requests welcome. Agentic coding tools are welcome to be used, but human review is mandatory.

Run `make bench-definition` for Criterion benchmarks of Rust, JavaScript, and Python declarations and references. Each case measures classification through `FileItem::is_definition_match`, with match ranges prepared before timing. The `mixed_256` cases classify shuffled batches of 256 lines; their throughput is reported in lines per second. File indexing, I/O, and finding query matches are excluded.

The `identifier_*_bytes` cases measure names of 16, 32, and 96 bytes. The `indented_*_bytes` cases measure the 255/256/257-byte boundary and rejection of 1 KiB and 16 KiB lines.

```sh
make bench-definition BENCH_ARGS='definition/rust --noplot'
```

## License

[MIT](./LICENSE) & open source forever.

## FAQ

### What does FFF stand for?

There is intentionally no single canonical definition. Pick your favourite:

- **F**ast **F**ile **F**inder
- **F**uzzy **F**ile **F**inder
- will search **F**iles **F**or **F**ood

The brand hex is `#F87216`, not `#FFF`. Logo variants: [orange](./assets/logo-orange.png) · [dark](./assets/logo-dark.png) · [light](./assets/logo-light.png).
