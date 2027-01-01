# fff

fff is a file search toolkit. It is faster than ripgrep and fzf and designed for a long running applications like file editors, ai agents, or file exploerers.

> [!Important performance information]  
> For the most optimized fff build use `zlob` feature. It requires zig v0.17.1 or newer to be installed on the machine.

With the default `libgit2` feature, include `-DSHA1DC_FORCE_ALIGNED_ACCESS` in `CFLAGS` when building on x86 or x86-64. This enables portable reads for Git buffers that can start at an unaligned address.
The FFF workspace sets this flag when `CFLAGS` is unset. Cargo ignores a dependency's workspace configuration when you build from another project.

## Features

- Fuzzy file name search 
- Typo resistance
- Frecency and query history ranking
- Native git support via libgit
- Advanced ranking 
- Grep functionality with SIMD optimized plain matcher and regex
- Multi grep using aho-corasick algorithm
- Bounded grep cache with owned file contents on Unix
- Cross platform support (Linux, Windows, MacOS)
- Advnaced constraints syntax allowing to prefilter based on git status, glob, extension, size, timing and more

## Performance

FFF uses parallel search, SIMD matching and an optional content index. On Unix, grep caches owned bytes.

With content indexing and `enable_mmap_cache` enabled on Unix, fff can save up to 1,024 high-priority files and summarize up to 2,048 other files of at least 32 KiB. It uses bytes already read during indexing and binary detection. Each group uses at most 8 MiB or one sixteenth of the cache budget, whichever is smaller.

A summary uses up to 128 KiB to record six-byte sequences starting at every other byte. For a literal at least seven bytes long, grep can skip the file if neither alignment is possible. The matcher verifies possible hits. If a matching line is too long for the scan window, grep can replace the summary with the full file when it fits the cache budget.

On Unix, grep can scan a file in 96 KiB windows, retrying with 256 KiB for long lines. Searches with surrounding context can use up to 1 MiB per window. Even when a file exceeds the cache budget, grep can keep a subset of up to 2,048 lines and 1 MiB of text, including context. Smart-case searches can reuse these lines across changes in capitalization.

For a regex such as `export.*class`, grep can check both required words before saving a line. It reuses that subset only if the second word still applies. A file anchor may only require checking the first line to rule out a file. Multiline matches use the full input.

Each entry uses one file slot. The byte limit covers saved text and summaries. A subset uses up to 32 KiB more for line numbers and byte offsets. Grep checks file identity, size and timestamps before reusing saved lines or summaries. If the cache cannot answer the query, grep reads the file again within the configured limit.

For searches without a time limit, workers can start large files early. Results and page boundaries still follow the file ranking.

For a one-off search, set `FilePickerOptions::cache_budget` to `Some(ContentCacheBudget::with_max_files(0))` to read through reusable buffers without retaining file contents.

On MacOS FFF is about 20-50 times faster than ripgrep for content search and around 10 times faster than fzf for file name search.

## Documentation

Refer rust docs https://docs.rs/crate/fff-search/latest
