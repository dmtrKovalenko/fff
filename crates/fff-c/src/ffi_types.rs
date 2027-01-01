//! FFI-compatible type definitions: all result types are `#[repr(C)]` structs
//! read directly from any language with C FFI — no JSON serialization.

use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::offset_of;
use std::ptr;

use crate::storage::Storage;
use fff::file_picker::FilePicker;
use fff::git::format_git_status;
use fff::{
    DirItem, DirSearchResult, FileItem, GrepMatch, GrepResult, Location, MixedItemRef,
    MixedSearchResult, Score, SearchResult,
};

// A nullable C string borrowed for this call. Only the FFI boundary supplies non-null values.
/// cbindgen:no-export
#[repr(transparent)]
#[derive(Default)]
pub struct FfiStr<'a>(*const c_char, std::marker::PhantomData<&'a CStr>);

impl FfiStr<'_> {
    pub(super) fn is_null(&self) -> bool {
        self.0.is_null()
    }

    pub(super) fn as_str(&self) -> Option<&str> {
        if self.is_null() {
            return None;
        }
        // SAFETY: callers keep the terminated string readable and immutable during the call.
        unsafe { CStr::from_ptr(self.0) }.to_str().ok()
    }

    pub(super) fn nonempty(&self) -> Option<&str> {
        self.as_str().filter(|s| !s.is_empty())
    }
}

/// Current used version of [`FffCreateOptions`].
pub const FFF_CREATE_OPTIONS_VERSION: u32 = 3;

/// Append-only options for `fff_create_instance_with`.
#[repr(C)]
#[derive(Default)]
pub struct FffCreateOptions<'a> {
    /// Set to [`FFF_CREATE_OPTIONS_VERSION`] when allocating; tells the
    /// library which trailing fields are populated.
    pub version: u32,
    /// Directory to index (required, non-NULL).
    pub base_path: FfiStr<'a>,
    /// Frecency LMDB database path. NULL/empty to skip frecency tracking.
    pub frecency_db_path: FfiStr<'a>,
    /// Query history LMDB database path. NULL/empty to skip query tracking.
    pub history_db_path: FfiStr<'a>,
    /// Cache high-priority files and summaries of larger files during content indexing on Unix.
    pub enable_mmap_cache: bool,
    /// Build content index after the initial scan for faster grep.
    pub enable_content_indexing: bool,
    /// Start a background file-system watcher for live updates.
    pub watch: bool,
    /// Enable AI-agent optimizations.
    pub ai_mode: bool,
    /// Tracing log file path. NULL/empty to skip log init.
    pub log_file_path: FfiStr<'a>,
    /// Log level: `"trace" | "debug" | "info" | "warn" | "error"`.
    /// NULL/empty defaults to `"info"`. Ignored when `log_file_path` is unset.
    pub log_level: FfiStr<'a>,
    /// Content cache file-count cap. 0 = auto.
    pub cache_budget_max_files: u64,
    /// Content cache byte cap. 0 = auto.
    pub cache_budget_max_bytes: u64,
    /// Per-file byte cap inside the content cache. 0 = auto.
    pub cache_budget_max_file_size: u64,
    /// Allow indexing the filesystem root (`/`). Off by default: root is rarely
    /// intended and floods the watcher with churn.
    pub enable_fs_root_scanning: bool,
    /// Allow indexing the user's home directory. Same trade-off as `enable_fs_root_scanning`.
    pub enable_home_dir_scanning: bool,
    // ----- v2 fields -----
    /// Follow symlinks during scan and watcher walks. Off by default: without
    /// external loop protection cyclic symlinks can wedge the watcher.
    pub follow_symlinks: bool,
    // ----- v3 fields -----
    /// Additional newline-separated `.gitignore` rules. NULL for none. Requires zlob.
    pub extra_ignore: FfiStr<'a>,
    /// Skip Git integration and Git ignore rules. Requires zlob.
    pub disable_git: bool,
    /// Skip rules from `.ignore` files. Requires zlob.
    pub disable_ignore_files: bool,
}

impl FffCreateOptions<'_> {
    pub fn defaults() -> Self {
        Self {
            version: FFF_CREATE_OPTIONS_VERSION,
            enable_mmap_cache: true,
            enable_content_indexing: true,
            watch: true,
            ..Self::default()
        }
    }

    pub(crate) unsafe fn read_versioned(opts: *const Self, version: u32) -> Self {
        const { assert!(FFF_CREATE_OPTIONS_VERSION == 3) };
        let last_flag = match version {
            1 => offset_of!(Self, enable_home_dir_scanning),
            2 => offset_of!(Self, follow_symlinks),
            _ => offset_of!(Self, disable_ignore_files),
        };

        // SAFETY: the caller supplies fields through the last flag, without trailing padding.
        let mut options = Self::defaults();
        unsafe {
            ptr::copy_nonoverlapping(
                opts.cast::<u8>(),
                (&raw mut options).cast::<u8>(),
                last_flag + size_of::<bool>(),
            );
        }
        options
    }
}

/// A file item returned by `fff_search`. Strings are owned by the parent
/// `FffSearchResult`; free everything with `fff_free_search_result`.
#[repr(C)]
pub struct FffFileItem {
    pub relative_path: *mut c_char,
    pub file_name: *mut c_char,
    pub git_status: *mut c_char,
    pub size: u64,
    pub modified: u64,
    pub access_frecency_score: i64,
    pub modification_frecency_score: i64,
    pub total_frecency_score: i64,
    pub is_binary: bool,
}

impl FffFileItem {
    fn from_item(item: &FileItem, picker: &FilePicker, storage: &Storage) -> Self {
        let path = item.relative_path(picker);
        FffFileItem {
            relative_path: storage.string(&path),
            file_name: storage.string(
                path.get(item.filename_offset_in_relative_path()..)
                    .unwrap_or_default(),
            ),
            git_status: storage.string(format_git_status(item.git_status)),
            size: item.size,
            modified: item.modified,
            access_frecency_score: item.access_frecency_score as i64,
            modification_frecency_score: item.modification_frecency_score as i64,
            total_frecency_score: item.total_frecency_score() as i64,
            is_binary: item.is_binary(),
        }
    }
}

/// Score breakdown for a search result.
#[repr(C)]
pub struct FffScore {
    pub total: i32,
    pub base_score: i32,
    pub filename_bonus: i32,
    pub special_filename_bonus: i32,
    pub frecency_boost: i32,
    pub distance_penalty: i32,
    pub current_file_penalty: i32,
    pub combo_match_boost: i32,
    pub path_alignment_bonus: i32,
    pub exact_match: bool,
    pub match_type: *mut c_char,
}

impl FffScore {
    fn array(scores: &[Score], storage: &Storage) -> *mut Self {
        storage.array(scores.iter().map(|s| Self::from_core(s, storage)))
    }

    fn from_core(score: &Score, storage: &Storage) -> Self {
        FffScore {
            total: score.total,
            base_score: score.base_score,
            filename_bonus: score.filename_bonus,
            special_filename_bonus: score.special_filename_bonus,
            frecency_boost: score.frecency_boost,
            distance_penalty: score.distance_penalty,
            current_file_penalty: score.current_file_penalty,
            combo_match_boost: score.combo_match_boost,
            path_alignment_bonus: score.path_alignment_bonus,
            exact_match: score.exact_match,
            match_type: storage.string(score.match_type),
        }
    }
}

/// Location parsed from a query string (e.g. `"file.ts:42:10"`). `tag`:
/// 0 = none, 1 = line, 2 = position (`line` + `col`),
/// 3 = range (`line`/`col` = start, `end_line`/`end_col` = end).
#[repr(C)]
#[derive(Default)]
pub struct FffLocation {
    pub tag: u8,
    pub line: i32,
    pub col: i32,
    pub end_line: i32,
    pub end_col: i32,
}

impl From<Option<&Location>> for FffLocation {
    fn from(loc: Option<&Location>) -> Self {
        match loc {
            None => Self::default(),
            Some(Location::Line(line)) => Self {
                tag: 1,
                line: *line,
                ..Self::default()
            },
            Some(Location::Position { line, col }) => Self {
                tag: 2,
                line: *line,
                col: *col,
                ..Self::default()
            },
            Some(Location::Range { start, end }) => Self {
                tag: 3,
                line: start.0,
                col: start.1,
                end_line: end.0,
                end_col: end.1,
            },
        }
    }
}

/// Search result returned by `fff_search`; free with `fff_free_search_result`.
#[repr(C)]
pub struct FffSearchResult {
    /// Heap array of `FffFileItem` (length = `count`).
    pub items: *mut FffFileItem,
    /// Heap array of `FffScore` (length = `count`).
    pub scores: *mut FffScore,
    /// Number of items/scores in the arrays.
    pub count: u32,
    /// Total number of files that matched the query.
    pub total_matched: u32,
    /// Total number of indexed files.
    pub total_files: u32,
    /// Location parsed from the query string.
    pub location: FffLocation,
}

impl FffSearchResult {
    /// Convert a core `SearchResult` into a heap-allocated `FffSearchResult`.
    pub fn from_core(result: &SearchResult, picker: &FilePicker) -> *mut Self {
        Storage::build(|storage| Self {
            items: storage.array(
                result
                    .items
                    .iter()
                    .map(|i| FffFileItem::from_item(i, picker, storage)),
            ),
            scores: FffScore::array(&result.scores, storage),
            count: result.items.len() as u32,
            total_matched: result.total_matched as u32,
            total_files: result.total_files as u32,
            location: FffLocation::from(result.location.as_ref()),
        })
    }
}

// ---------------------------------------------------------------------------
// Grep result types
// ---------------------------------------------------------------------------

/// A byte range within a matched line, used for highlighting.
#[repr(C)]
pub struct FffMatchRange {
    pub start: u32,
    pub end: u32,
}

/// A single grep match with file and line information. Strings and arrays are
/// owned by the parent `FffGrepResult`; free everything with `fff_free_grep_result`.
#[repr(C)]
pub struct FffGrepMatch {
    // -- pointers (8 bytes each) --
    pub relative_path: *mut c_char,
    pub file_name: *mut c_char,
    pub git_status: *mut c_char,
    pub line_content: *mut c_char,
    pub match_ranges: *mut FffMatchRange,
    pub context_before: *mut *mut c_char,
    pub context_after: *mut *mut c_char,
    // -- 8-byte numeric fields --
    pub size: u64,
    pub modified: u64,
    pub total_frecency_score: i64,
    pub access_frecency_score: i64,
    pub modification_frecency_score: i64,
    pub line_number: u64,
    pub byte_offset: u64,
    // -- 4-byte fields --
    pub col: u32,
    pub match_ranges_count: u32,
    pub context_before_count: u32,
    pub context_after_count: u32,
    // -- 2-byte fields --
    pub fuzzy_score: u16,
    // -- 1-byte fields --
    pub has_fuzzy_score: bool,
    pub is_binary: bool,
    pub is_definition: bool,
}

impl FffGrepMatch {
    fn from_core_with_file(
        m: &GrepMatch,
        file: &FileItem,
        picker: &FilePicker,
        storage: &Storage,
    ) -> Self {
        let file = FffFileItem::from_item(file, picker, storage);
        let ranges = m
            .match_byte_offsets
            .iter()
            .map(|&(start, end)| FffMatchRange { start, end });
        FffGrepMatch {
            relative_path: file.relative_path,
            file_name: file.file_name,
            git_status: file.git_status,
            line_content: storage.string(&m.line_content),
            match_ranges: storage.array(ranges),
            context_before: storage.strings(&m.context_before),
            context_after: storage.strings(&m.context_after),
            size: file.size,
            modified: file.modified,
            total_frecency_score: file.total_frecency_score,
            access_frecency_score: file.access_frecency_score,
            modification_frecency_score: file.modification_frecency_score,
            line_number: m.line_number,
            byte_offset: m.byte_offset,
            col: m.col as u32,
            match_ranges_count: m.match_byte_offsets.len() as u32,
            context_before_count: m.context_before.len() as u32,
            context_after_count: m.context_after.len() as u32,
            fuzzy_score: m.fuzzy_score.unwrap_or_default(),
            has_fuzzy_score: m.fuzzy_score.is_some(),
            is_binary: file.is_binary,
            is_definition: m.is_definition,
        }
    }
}

/// Grep result returned by `fff_live_grep` and `fff_multi_grep`;
/// free with `fff_free_grep_result`.
#[repr(C)]
pub struct FffGrepResult {
    /// Heap array of `FffGrepMatch` (length = `count`).
    pub items: *mut FffGrepMatch,
    /// Number of matches in the `items` array.
    pub count: u32,
    /// Total number of matches (always equal to `count`).
    pub total_matched: u32,
    /// Number of files actually opened and searched in this call.
    pub total_files_searched: u32,
    /// Total number of indexed files (before any filtering).
    pub total_files: u32,
    /// Number of files eligible for search after filtering.
    pub filtered_file_count: u32,
    /// File offset for the next page. 0 if all files have been searched.
    pub next_file_offset: u32,
    /// Regex compilation error when falling back to literal matching. Null if none.
    pub regex_fallback_error: *mut c_char,
}

impl FffGrepResult {
    /// Convert a core `GrepResult` into a heap-allocated `FffGrepResult`.
    pub fn from_core(result: &GrepResult, picker: &FilePicker) -> *mut Self {
        Storage::build(|storage| Self {
            items: storage.array(result.matches.iter().map(|m| {
                FffGrepMatch::from_core_with_file(m, result.files[m.file_index], picker, storage)
            })),
            count: result.matches.len() as u32,
            total_matched: result.matches.len() as u32,
            total_files_searched: result.total_files_searched as u32,
            total_files: result.total_files as u32,
            filtered_file_count: result.filtered_file_count as u32,
            next_file_offset: result.next_file_offset as u32,
            regex_fallback_error: match &result.regex_fallback_error {
                Some(e) => storage.string(e),
                None => ptr::null_mut(),
            },
        })
    }
}

/// Result envelope returned by all `fff_*` functions.
///
/// Heap-allocated. The caller must free it with `fff_free_result`. Calling `fff_free_result`
/// **does not** deallocate the underlying `handle` pointer. It needs to be cleaned separately.
/// see (`fff_destroy`, `fff_free_search_result`, `fff_free_grep_result`, `fff_free_string`, etc.).
///
/// Depending on the function, the payload is delivered through different fields:
///
/// | Function                   | Payload field | Type                          |
/// |----------------------------|---------------|-------------------------------|
/// | `fff_create_instance`      | `handle`      | opaque instance pointer       |
/// | `fff_search`               | `handle`      | `*mut FffSearchResult`        |
/// | `fff_live_grep`            | `handle`      | `*mut FffGrepResult`          |
/// | `fff_multi_grep`           | `handle`      | `*mut FffGrepResult`          |
/// | `fff_get_scan_progress`    | `handle`      | `*mut FffScanProgress`        |
/// | `fff_health_check`         | `handle`      | `*mut c_char` (JSON string)   |
/// | `fff_get_historical_query` | `handle`      | `*mut c_char` (string or null)|
/// | `fff_wait_for_scan`        | `int_value`   | 1 = completed, 0 = timed out  |
/// | `fff_wait_for_indexing_complete` | `int_value` | 1 = completed, 0 = timed out |
/// | `fff_track_query`          | `int_value`   | 1 = success, 0 = failure      |
/// | `fff_refresh_git_status`   | `int_value`   | number of files updated       |
/// | `fff_scan_files`           | (none)        | success flag only             |
/// | `fff_restart_index`        | (none)        | success flag only             |
///
/// On failure, `success` is false and `error` contains the message.
#[repr(C)]
#[derive(Default)]
pub struct FffResult {
    /// Whether the operation succeeded.
    pub success: bool,
    /// Borrowed error message until `fff_free_result`. Null on success.
    pub error: *mut c_char,
    /// Opaque pointer payload. May be null.
    pub handle: *mut c_void,
    /// Integer payload for simple return values (bool as 0/1, counts, etc.).
    pub int_value: i64,
}

impl FffResult {
    pub(super) fn missing_instance() -> *mut Self {
        Self::err("Instance handle is null. Create one with fff_create_instance first.")
    }

    pub fn ok_empty() -> *mut Self {
        Self::ok_int(0)
    }

    /// Create a successful result with an integer value.
    pub fn ok_int(value: i64) -> *mut Self {
        Storage::build(|_| Self {
            success: true,
            int_value: value,
            ..Self::default()
        })
    }

    /// Create a successful result carrying an opaque pointer (handle, typed struct, or string).
    pub fn ok_handle(handle: *mut c_void) -> *mut Self {
        Storage::build(|_| Self {
            success: true,
            handle,
            ..Self::default()
        })
    }

    /// Create a successful result carrying a C string in the `handle` field.
    /// The caller must free it with `fff_free_string`.
    pub fn ok_string(s: &str) -> *mut Self {
        Self::ok_handle(CString::new(s).unwrap_or_default().into_raw().cast())
    }

    /// Create an error result, returned as heap pointer.
    pub fn err(error: &str) -> *mut Self {
        Storage::build(|storage| Self {
            error: storage.string(error),
            ..Self::default()
        })
    }
}

/// A directory item returned by `fff_search_directories`. Strings are owned by
/// the parent `FffDirSearchResult`; free everything with `fff_free_dir_search_result`.
#[repr(C)]
pub struct FffDirItem {
    pub relative_path: *mut c_char,
    pub dir_name: *mut c_char,
    pub max_access_frecency: i32,
}

impl FffDirItem {
    fn from_item(item: &DirItem, picker: &FilePicker, storage: &Storage) -> Self {
        FffDirItem {
            relative_path: storage.string(&item.relative_path(picker)),
            dir_name: storage.string(&item.dir_name(picker)),
            max_access_frecency: item.max_access_frecency(),
        }
    }
}

/// Directory search result returned by `fff_search_directories`;
/// free with `fff_free_dir_search_result`.
#[repr(C)]
pub struct FffDirSearchResult {
    /// Heap array of `FffDirItem` (length = `count`).
    pub items: *mut FffDirItem,
    /// Heap array of `FffScore` (length = `count`).
    pub scores: *mut FffScore,
    /// Number of items/scores in the arrays.
    pub count: u32,
    /// Total number of directories that matched the query.
    pub total_matched: u32,
    /// Total number of indexed directories.
    pub total_dirs: u32,
}

impl FffDirSearchResult {
    /// Convert a core `DirSearchResult` into a heap-allocated `FffDirSearchResult`.
    pub fn from_core(result: &DirSearchResult, picker: &FilePicker) -> *mut Self {
        Storage::build(|storage| Self {
            items: storage.array(
                result
                    .items
                    .iter()
                    .map(|i| FffDirItem::from_item(i, picker, storage)),
            ),
            scores: FffScore::array(&result.scores, storage),
            count: result.items.len() as u32,
            total_matched: result.total_matched as u32,
            total_dirs: result.total_dirs as u32,
        })
    }
}

/// A single item in a mixed (files + directories) search result.
/// `item_type`: 0 = file, 1 = directory. Strings are owned by the parent
/// `FffMixedSearchResult`.
#[repr(C)]
#[derive(Default)]
pub struct FffMixedItem {
    /// 0 = file, 1 = directory.
    pub item_type: u8,
    pub relative_path: *mut c_char,
    /// Filename for files, last directory segment for directories.
    pub display_name: *mut c_char,
    pub git_status: *mut c_char,
    pub size: u64,
    pub modified: u64,
    /// Access frecency for files; max among immediate children for directories.
    pub access_frecency_score: i64,
    /// Always 0 for directories
    pub modification_frecency_score: i64,
    /// For directories, equal to the access frecency score.
    pub total_frecency_score: i64,
    /// Always 0 for directories
    pub is_binary: bool,
}

impl FffMixedItem {
    fn from_mixed_ref(item: &MixedItemRef<'_>, picker: &FilePicker, storage: &Storage) -> Self {
        match item {
            MixedItemRef::File(file) => {
                let file = FffFileItem::from_item(file, picker, storage);
                FffMixedItem {
                    item_type: 0,
                    relative_path: file.relative_path,
                    display_name: file.file_name,
                    git_status: file.git_status,
                    size: file.size,
                    modified: file.modified,
                    access_frecency_score: file.access_frecency_score,
                    modification_frecency_score: file.modification_frecency_score,
                    total_frecency_score: file.total_frecency_score,
                    is_binary: file.is_binary,
                }
            }
            MixedItemRef::Dir(dir) => {
                let score = i64::from(dir.max_access_frecency());
                FffMixedItem {
                    item_type: 1,
                    relative_path: storage.string(&dir.relative_path(picker)),
                    display_name: storage.string(&dir.dir_name(picker)),
                    git_status: storage.string(""),
                    access_frecency_score: score,
                    total_frecency_score: score,
                    ..Self::default()
                }
            }
        }
    }
}

/// Mixed search result returned by `fff_search_mixed`
/// free with `fff_free_mixed_search_result`.
#[repr(C)]
pub struct FffMixedSearchResult {
    /// Heap array of `FffMixedItem` (length = `count`).
    pub items: *mut FffMixedItem,
    /// Heap array of `FffScore` (length = `count`).
    pub scores: *mut FffScore,
    /// Number of items/scores in the arrays.
    pub count: u32,
    /// Total number of items (files + dirs) that matched the query.
    pub total_matched: u32,
    /// Total number of indexed files.
    pub total_files: u32,
    /// Total number of indexed directories.
    pub total_dirs: u32,
    /// Location parsed from the query string.
    pub location: FffLocation,
}

impl FffMixedSearchResult {
    /// Convert a core `MixedSearchResult` into a heap-allocated `FffMixedSearchResult`.
    pub fn from_core(result: &MixedSearchResult, picker: &FilePicker) -> *mut Self {
        Storage::build(|storage| Self {
            items: storage.array(
                result
                    .items
                    .iter()
                    .map(|i| FffMixedItem::from_mixed_ref(i, picker, storage)),
            ),
            scores: FffScore::array(&result.scores, storage),
            count: result.items.len() as u32,
            total_matched: result.total_matched as u32,
            total_files: result.total_files as u32,
            total_dirs: result.total_dirs as u32,
            location: FffLocation::from(result.location.as_ref()),
        })
    }
}

/// Scan progress returned by `fff_get_scan_progress`.
/// The caller must free this with `fff_free_scan_progress`.
#[repr(C)]
pub struct FffScanProgress {
    pub scanned_files_count: u64,
    pub is_scanning: bool,
    pub is_watcher_ready: bool,
    pub is_warmup_complete: bool,
}

impl From<fff::file_picker::ScanProgress> for FffScanProgress {
    fn from(p: fff::file_picker::ScanProgress) -> Self {
        Self {
            scanned_files_count: p.scanned_files_count as u64,
            is_scanning: p.is_scanning,
            is_watcher_ready: p.is_watcher_ready,
            is_warmup_complete: p.is_warmup_complete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn mixed_directory_scores_include_recent_access() {
        let mut picker = FilePicker::new(fff::FilePickerOptions {
            base_path: env!("CARGO_MANIFEST_DIR").into(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let dir = picker.get_dirs().first().unwrap();
        dir.update_frecency_if_larger(217);
        let storage = Storage::default();
        let item = FffMixedItem::from_mixed_ref(&MixedItemRef::Dir(dir), &picker, &storage);
        assert_eq!(item.access_frecency_score, 217);
        assert_eq!(item.total_frecency_score, 217);
        assert_eq!(item.modification_frecency_score, 0);
    }

    #[test]
    fn exact_option_prefixes_need_no_trailing_padding() {
        type Opts = FffCreateOptions<'static>;
        let follow = offset_of!(Opts, follow_symlinks);
        let end = offset_of!(Opts, disable_ignore_files) + size_of::<bool>();
        for (version, len) in [(1u32, follow), (2, follow + 1), (3, end)] {
            let mut data = vec![0u8; len];
            data[..4].copy_from_slice(&version.to_ne_bytes());
            data[offset_of!(Opts, enable_home_dir_scanning)] = 1;
            if version >= 2 {
                data[follow] = 1;
            }
            if version == 3 {
                data[end - 1] = 1;
            }
            // SAFETY: only the initialized prefix for this version is copied, byte by byte.
            let opts = unsafe { Opts::read_versioned(data.as_ptr().cast(), version) };
            assert_eq!(opts.version, version);
            assert!(opts.enable_home_dir_scanning);
            assert_eq!(opts.follow_symlinks, version >= 2);
            assert_eq!(opts.disable_ignore_files, version >= 3);
            assert!(!opts.enable_mmap_cache && !opts.watch && opts.base_path.is_null());
        }
    }

    #[test]
    fn nullable_strings_and_default_options() {
        let defaults = FffCreateOptions::defaults();
        assert_eq!(defaults.version, FFF_CREATE_OPTIONS_VERSION);
        assert!(defaults.enable_mmap_cache && defaults.enable_content_indexing && defaults.watch);
        assert!(defaults.base_path.is_null());
        for (s, expected) in [(c"needle", Some("needle")), (c"", None), (c"\xff", None)] {
            let input = FfiStr(s.as_ptr(), std::marker::PhantomData);
            assert!(!input.is_null());
            assert_eq!(input.nonempty(), expected);
        }
    }

    // THIS TEST HAVE TO BE NEVER UPDATED ONLY ADDED NEW FIELDS
    // this is needed to ensure ABI backward compatibility
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn fff_create_options_layout_is_stable_64bit() {
        assert_eq!(size_of::<crate::LegacyCreateOptions>(), 88);
        assert_eq!(align_of::<crate::LegacyCreateOptions>(), 8);
        assert_eq!(offset_of!(crate::LegacyCreateOptions, follow_symlinks), 82);
        assert_eq!(size_of::<FffCreateOptions>(), 104);
        assert_eq!(align_of::<FffCreateOptions>(), 8);

        assert_eq!(offset_of!(FffCreateOptions, version), 0);
        assert_eq!(offset_of!(FffCreateOptions, base_path), 8);
        assert_eq!(offset_of!(FffCreateOptions, frecency_db_path), 16);
        assert_eq!(offset_of!(FffCreateOptions, history_db_path), 24);
        assert_eq!(offset_of!(FffCreateOptions, enable_mmap_cache), 32);
        assert_eq!(offset_of!(FffCreateOptions, enable_content_indexing), 33);
        assert_eq!(offset_of!(FffCreateOptions, watch), 34);
        assert_eq!(offset_of!(FffCreateOptions, ai_mode), 35);
        assert_eq!(offset_of!(FffCreateOptions, log_file_path), 40);
        assert_eq!(offset_of!(FffCreateOptions, log_level), 48);
        assert_eq!(offset_of!(FffCreateOptions, cache_budget_max_files), 56);
        assert_eq!(offset_of!(FffCreateOptions, cache_budget_max_bytes), 64);
        assert_eq!(offset_of!(FffCreateOptions, cache_budget_max_file_size), 72);
        assert_eq!(offset_of!(FffCreateOptions, enable_fs_root_scanning), 80);
        assert_eq!(offset_of!(FffCreateOptions, enable_home_dir_scanning), 81);
        assert_eq!(offset_of!(FffCreateOptions, follow_symlinks), 82);
        assert_eq!(offset_of!(FffCreateOptions, extra_ignore), 88);
        assert_eq!(offset_of!(FffCreateOptions, disable_git), 96);
        assert_eq!(offset_of!(FffCreateOptions, disable_ignore_files), 97);
    }
}
