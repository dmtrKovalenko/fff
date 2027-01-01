//! C FFI bindings for fff-core, usable from any language with C FFI
//! (Bun, Node.js, Python, Ruby, etc.).
//!
//! All state is owned by an opaque instance handle: create with
//! `fff_create_instance*`, pass to every call, free with `fff_destroy`.
//! Multiple instances can coexist in one process.
//!
//! Conventions: every returned `*mut FffResult` is freed with
//! `fff_free_result`; optional string params take NULL/empty; numeric 0 means
//! "use default" unless documented otherwise; grep mode `u8` is 0 = plain
//! text, 1 = regex, 2 = fuzzy; multi-grep patterns are `\n`-separated.

use std::ffi::{CString, c_char, c_void};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use fff::shared::SharedQueryTracker;
use storage::Owned;

mod accessors;
mod ffi_types;
mod layers;
mod storage;
mod watch;

use fff::file_picker::{FilePicker, FilePickerIgnoreOptions};
use fff::frecency::FrecencyTracker;
use fff::query_tracker::QueryTracker;
use fff::{DbHealthChecker, FFFMode, FuzzySearchOptions, PaginationArgs, QueryParser};
use fff::{SharedFilePicker, SharedFrecency};
use ffi_types::{
    FFF_CREATE_OPTIONS_VERSION, FffCreateOptions, FffDirItem, FffDirSearchResult, FffFileItem,
    FffGrepMatch, FffGrepResult, FffMixedItem, FffMixedSearchResult, FffResult, FffScanProgress,
    FffScore, FffSearchResult, FfiStr,
};

// The C header spells both handles as void pointers. Only destroy takes ownership.
/// cbindgen:no-export
#[repr(transparent)]
pub struct InstanceRef<'a>(Option<&'a FffInstance>);

/// cbindgen:no-export
#[repr(transparent)]
pub struct OwnedInstance(Option<Box<FffInstance>>);

#[doc = "cbindgen:no-export"]
#[derive(Default)]
struct FffInstance {
    picker: SharedFilePicker,
    frecency: SharedFrecency,
    query_tracker: SharedQueryTracker,
    watch_callback: Arc<watch::WatchCallbackSlot>,
}

/// Create a new file finder instance (legacy 8-arg positional signature).
///
/// @deprecated Use [`fff_create_instance_with`]. The `use_unsafe_no_lock` parameter is ignored.
///
/// ## Safety
/// See `fff_create_instance_with`.
#[deprecated(
    since = "0.8.5",
    note = "Use fff_create_instance_with with a pointer to FffCreateOptions instead."
)]
#[unsafe(no_mangle)]
pub extern "C" fn fff_create_instance(
    base_path: FfiStr<'_>,
    frecency_db_path: FfiStr<'_>,
    history_db_path: FfiStr<'_>,
    _use_unsafe_no_lock: bool,
    enable_mmap_cache: bool,
    enable_content_indexing: bool,
    watch: bool,
    ai_mode: bool,
) -> *mut FffResult {
    let mut opts = FffCreateOptions::defaults();
    opts.base_path = base_path;
    opts.frecency_db_path = frecency_db_path;
    opts.history_db_path = history_db_path;
    opts.enable_mmap_cache = enable_mmap_cache;
    opts.enable_content_indexing = enable_content_indexing;
    opts.watch = watch;
    opts.ai_mode = ai_mode;
    create_instance(opts)
}

/// Create a new file finder instance (legacy 13-arg positional signature).
///
/// @deprecated Use [`fff_create_instance_with`]. The `use_unsafe_no_lock` parameter is ignored.
///
/// ## Safety
/// See `fff_create_instance_with`.
#[deprecated(
    since = "0.8.5",
    note = "Use fff_create_instance_with with a pointer to FffCreateOptions instead."
)]
#[unsafe(no_mangle)]
pub extern "C" fn fff_create_instance2(
    base_path: FfiStr<'_>,
    frecency_db_path: FfiStr<'_>,
    history_db_path: FfiStr<'_>,
    _use_unsafe_no_lock: bool,
    enable_mmap_cache: bool,
    enable_content_indexing: bool,
    watch: bool,
    ai_mode: bool,
    log_file_path: FfiStr<'_>,
    log_level: FfiStr<'_>,
    cache_budget_max_files: u64,
    cache_budget_max_bytes: u64,
    cache_budget_max_file_size: u64,
) -> *mut FffResult {
    let mut opts = FffCreateOptions::defaults();
    opts.base_path = base_path;
    opts.frecency_db_path = frecency_db_path;
    opts.history_db_path = history_db_path;
    opts.enable_mmap_cache = enable_mmap_cache;
    opts.enable_content_indexing = enable_content_indexing;
    opts.watch = watch;
    opts.ai_mode = ai_mode;
    opts.log_file_path = log_file_path;
    opts.log_level = log_level;
    opts.cache_budget_max_files = cache_budget_max_files;
    opts.cache_budget_max_bytes = cache_budget_max_bytes;
    opts.cache_budget_max_file_size = cache_budget_max_file_size;
    create_instance(opts)
}

/// Create a file finder from versioned options. `base_path` is required.
///
/// # Safety
/// Pass a pointer to initialized fields through the version specified in `opts.version`.
/// String pointers must be NUL-terminated UTF-8 or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_create_instance_with(
    opts: *const FffCreateOptions<'_>,
) -> *mut FffResult {
    if opts.is_null() {
        return FffResult::err("opts is null");
    }
    // SAFETY: even a short options buffer starts with the four-byte version.
    let version = unsafe { opts.cast::<u32>().read_unaligned() };
    if version == 0 || version > FFF_CREATE_OPTIONS_VERSION {
        return FffResult::err(&format!(
            "Unsupported FffCreateOptions version {} (library understands up to {})",
            version, FFF_CREATE_OPTIONS_VERSION
        ));
    }
    // SAFETY: the caller initialized the prefix for the validated version.
    create_instance(unsafe { FffCreateOptions::read_versioned(opts, version) })
}

fn create_instance(opts: FffCreateOptions<'_>) -> *mut FffResult {
    let base_path_str = match opts.base_path.nonempty() {
        Some(s) => s.to_string(),
        None => return FffResult::err("opts.base_path is null or empty"),
    };

    let extra_ignore = if opts.extra_ignore.is_null() {
        Arc::default()
    } else {
        let Some(rules) = opts.extra_ignore.as_str() else {
            return FffResult::err("extra_ignore is not valid UTF-8");
        };
        rules.lines().map(str::to_owned).collect()
    };
    let ignore_options = FilePickerIgnoreOptions {
        extra_ignore,
        disable_git: opts.disable_git,
        disable_ignore_files: opts.disable_ignore_files,
    };

    if let Some(log_path) = opts.log_file_path.nonempty() {
        let level = opts.log_level.nonempty();
        if let Err(e) = fff::log::init_tracing(log_path, level, None) {
            return FffResult::err(&format!("Failed to init tracing: {}", e));
        }
    }

    let frecency_path = opts.frecency_db_path.nonempty().map(|s| s.to_string());
    let history_path = opts.history_db_path.nonempty().map(|s| s.to_string());

    let shared_picker = SharedFilePicker::default();
    let shared_frecency = SharedFrecency::default();
    let query_tracker = SharedQueryTracker::default();

    if let Some(ref frecency_path) = frecency_path {
        if let Some(parent) = PathBuf::from(frecency_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        match FrecencyTracker::open(frecency_path) {
            Ok(tracker) => {
                if let Err(e) = shared_frecency.init(tracker) {
                    return FffResult::err(&format!("Failed to acquire frecency lock: {}", e));
                }
            }
            Err(e) => return FffResult::err(&format!("Failed to init frecency db: {}", e)),
        }
    }

    if let Some(ref history_path) = history_path {
        if let Some(parent) = PathBuf::from(history_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        match QueryTracker::open(history_path) {
            Ok(tracker) => {
                if let Err(e) = query_tracker.init(tracker) {
                    return FffResult::err(&format!("Failed to acquire query tracker lock: {}", e));
                }
            }
            Err(e) => return FffResult::err(&format!("Failed to init query tracker db: {}", e)),
        }
    }

    let mode = if opts.ai_mode {
        FFFMode::Ai
    } else {
        FFFMode::Neovim
    };

    let cache_budget = fff::ContentCacheBudget::from_overrides(
        opts.cache_budget_max_files as usize,
        opts.cache_budget_max_bytes,
        opts.cache_budget_max_file_size,
    );

    if let Err(e) = FilePicker::new_with_shared_state_and_ignore_options(
        shared_picker.clone(),
        shared_frecency.clone(),
        fff::FilePickerOptions {
            base_path: base_path_str,
            enable_mmap_cache: opts.enable_mmap_cache,
            enable_content_indexing: opts.enable_content_indexing,
            watch: opts.watch,
            mode,
            cache_budget,
            follow_symlinks: opts.follow_symlinks,
            enable_fs_root_scanning: opts.enable_fs_root_scanning,
            enable_home_dir_scanning: opts.enable_home_dir_scanning,
            git_recency: Default::default(),
        },
        ignore_options,
    ) {
        return FffResult::err(&format!("Failed to init file picker: {}", e));
    }

    let instance = Box::new(FffInstance {
        picker: shared_picker,
        frecency: shared_frecency,
        query_tracker,
        watch_callback: Arc::default(),
    });

    let fff_handle = Box::into_raw(instance) as *mut c_void;
    FffResult::ok_handle(fff_handle)
}

// The exported by-value symbol keeps its original ABI.
#[repr(C)]
struct LegacyCreateOptions {
    version: u32,
    base_path: *const c_char,
    frecency_db_path: *const c_char,
    history_db_path: *const c_char,
    enable_mmap_cache: bool,
    enable_content_indexing: bool,
    watch: bool,
    ai_mode: bool,
    log_file_path: *const c_char,
    log_level: *const c_char,
    cache_budget_max_files: u64,
    cache_budget_max_bytes: u64,
    cache_budget_max_file_size: u64,
    enable_fs_root_scanning: bool,
    enable_home_dir_scanning: bool,
    follow_symlinks: std::mem::MaybeUninit<bool>,
}

#[unsafe(no_mangle)]
unsafe extern "C" fn fff_create_instance_with_value(opts: LegacyCreateOptions) -> *mut FffResult {
    if opts.version > 2 {
        return FffResult::err("The by-value symbol accepts FffCreateOptions versions 1 and 2");
    }
    unsafe { fff_create_instance_with((&raw const opts).cast()) }
}

/// Destroy a file finder instance and free all its resources.
///
/// ## Safety
/// Pass a live instance once, after all other calls on it have returned, or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_destroy(fff_handle: OwnedInstance) {
    let Some(instance) = fff_handle.0 else { return };

    // The C callback and user_data may be freed as soon as this returns.
    instance.picker.shutdown_watches_and_wait();
    instance.watch_callback.clear();

    // Drop the index and databases outside their locks.
    drop(instance.picker.write().map(|mut guard| guard.take()));
    drop(instance.frecency.write().map(|mut guard| guard.take()));
    drop(instance.query_tracker.write().map(|mut guard| guard.take()));
}

/// Perform fuzzy search on indexed files.
///
/// `current_file` deprioritizes the currently open file (NULL/empty to skip).
/// Zero picks the default: `max_threads` auto, `page_size` 100,
/// `combo_boost_multiplier` 100, `min_combo_count` 3.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `query` and `current_file` must be valid null-terminated UTF-8 strings or NULL.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search(
    fff_handle: InstanceRef<'_>,
    query: FfiStr<'_>,
    current_file: FfiStr<'_>,
    max_threads: u32,
    page_index: u32,
    page_size: u32,
    combo_boost_multiplier: i32,
    min_combo_count: u32,
) -> *mut FffResult {
    search(
        fff_handle,
        query,
        current_file,
        max_threads,
        page_index,
        page_size,
        SearchKind::Files(combo_boost_multiplier, min_combo_count),
    )
}

/// Glob-only search: filter indexed files by a single glob pattern (passed
/// through verbatim, no query parsing), rank by frecency, and paginate.
///
/// `current_file` deprioritizes the currently open file (NULL/empty to skip).
/// Zero picks the default: `max_threads` auto, `page_size` 100.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `pattern` and `current_file` must be valid null-terminated UTF-8 strings or NULL.
#[unsafe(no_mangle)]
pub extern "C" fn fff_glob(
    fff_handle: InstanceRef<'_>,
    pattern: FfiStr<'_>,
    current_file: FfiStr<'_>,
    max_threads: u32,
    page_index: u32,
    page_size: u32,
) -> *mut FffResult {
    search(
        fff_handle,
        pattern,
        current_file,
        max_threads,
        page_index,
        page_size,
        SearchKind::Glob,
    )
}

/// Perform fuzzy search on indexed directories.
///
/// `current_file` is used for distance scoring (NULL/empty to skip).
/// Zero picks the default: `max_threads` auto, `page_size` 100.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `query` and `current_file` must be valid null-terminated UTF-8 strings or NULL.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search_directories(
    fff_handle: InstanceRef<'_>,
    query: FfiStr<'_>,
    current_file: FfiStr<'_>,
    max_threads: u32,
    page_index: u32,
    page_size: u32,
) -> *mut FffResult {
    search(
        fff_handle,
        query,
        current_file,
        max_threads,
        page_index,
        page_size,
        SearchKind::Directories,
    )
}

/// Perform a mixed fuzzy search across both files and directories.
///
/// Returns one flat list interleaved by descending total score; each item's
/// `item_type` is 0 = file, 1 = directory. Parameters as in [`fff_search`].
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `query` and `current_file` must be valid null-terminated UTF-8 strings or NULL.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search_mixed(
    fff_handle: InstanceRef<'_>,
    query: FfiStr<'_>,
    current_file: FfiStr<'_>,
    max_threads: u32,
    page_index: u32,
    page_size: u32,
    combo_boost_multiplier: i32,
    min_combo_count: u32,
) -> *mut FffResult {
    search(
        fff_handle,
        query,
        current_file,
        max_threads,
        page_index,
        page_size,
        SearchKind::Mixed(combo_boost_multiplier, min_combo_count),
    )
}

/// Perform content search (grep) across indexed files.
///
/// `query` supports constraint syntax like `*.rs pattern`; `mode` is
/// 0 = plain text (SIMD), 1 = regex, 2 = fuzzy. Zero picks the default:
/// `max_file_size` 10 MB, `page_limit` 50, `max_matches_per_file` and
/// `time_budget_ms` unlimited. `smart_case` is case-insensitive for
/// all-lowercase queries. `classify_definitions`: 0 = off, 1 = classify,
/// 2 = definition_only, 3 = usage_only.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `query` must be a valid null-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn fff_live_grep(
    fff_handle: InstanceRef<'_>,
    query: FfiStr<'_>,
    mode: u8,
    max_file_size: u64,
    max_matches_per_file: u32,
    smart_case: bool,
    file_offset: u32,
    page_limit: u32,
    time_budget_ms: u64,
    before_context: u32,
    after_context: u32,
    classify_definitions: u8,
) -> *mut FffResult {
    fff_live_grep_ex(
        fff_handle,
        query,
        mode,
        max_file_size,
        max_matches_per_file,
        smart_case,
        file_offset,
        page_limit,
        time_budget_ms,
        false,
        before_context,
        after_context,
        classify_definitions,
    )
}

/// [`fff_live_grep`] plus `enforce_time_budget`: when true the budget also bounds
/// zero-match searches and `next_file_offset` resumes at the first unsearched file.
///
/// ## Safety
/// Same as [`fff_live_grep`].
#[unsafe(no_mangle)]
pub extern "C" fn fff_live_grep_ex(
    fff_handle: InstanceRef<'_>,
    query: FfiStr<'_>,
    mode: u8,
    max_file_size: u64,
    max_matches_per_file: u32,
    smart_case: bool,
    file_offset: u32,
    page_limit: u32,
    time_budget_ms: u64,
    enforce_time_budget: bool,
    before_context: u32,
    after_context: u32,
    classify_definitions: u8,
) -> *mut FffResult {
    let Some(classify_definitions) = fff::DefinitionMode::from_u8(classify_definitions) else {
        return FffResult::err(
            "classify_definitions must be 0 (off), 1 (classify), 2 (definition_only), or 3 (usage_only)",
        );
    };
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    let query_str = match query.as_str() {
        Some(s) => s,
        None => return FffResult::err("Query is null or invalid UTF-8"),
    };

    inst.with_search_picker(|picker| {
        let parsed = if picker.mode().is_ai() {
            fff::QueryParser::new(fff_query_parser::AiGrepConfig).parse(query_str)
        } else {
            fff::grep::parse_grep_query(query_str)
        };

        let options = fff::GrepSearchOptions {
            max_file_size: default_if_zero(max_file_size, fff::constants::MAX_FFFILE_SIZE),
            max_matches_per_file: max_matches_per_file as usize,
            smart_case,
            file_offset: file_offset as usize,
            page_limit: default_if_zero(page_limit, 50) as usize,
            mode: grep_mode_from_u8(mode),
            time_budget_ms,
            enforce_time_budget,
            before_context: before_context as usize,
            after_context: after_context as usize,
            classify_definitions,
            ..Default::default()
        };

        let result = picker.grep(&parsed, &options);
        FffResult::ok_handle(FffGrepResult::from_core(&result, picker).cast())
    })
}

/// Multi-pattern OR search (SIMD Aho-Corasick): lines matching ANY pattern.
///
/// `patterns_joined` is `\n`-separated (e.g. `"foo\nbar"`); `constraints` is an
/// optional file filter like `"*.rs"` or `"/src/"` (NULL/empty to skip).
/// Remaining parameters as in [`fff_live_grep`].
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `patterns_joined` and `constraints` must be valid null-terminated UTF-8 or NULL.
#[unsafe(no_mangle)]
pub extern "C" fn fff_multi_grep(
    fff_handle: InstanceRef<'_>,
    patterns_joined: FfiStr<'_>,
    constraints: FfiStr<'_>,
    max_file_size: u64,
    max_matches_per_file: u32,
    smart_case: bool,
    file_offset: u32,
    page_limit: u32,
    time_budget_ms: u64,
    before_context: u32,
    after_context: u32,
    classify_definitions: u8,
) -> *mut FffResult {
    fff_multi_grep_ex(
        fff_handle,
        patterns_joined,
        constraints,
        max_file_size,
        max_matches_per_file,
        smart_case,
        file_offset,
        page_limit,
        time_budget_ms,
        false,
        before_context,
        after_context,
        classify_definitions,
    )
}

/// [`fff_multi_grep`] plus `enforce_time_budget`, as in [`fff_live_grep_ex`].
///
/// ## Safety
/// Same as [`fff_multi_grep`].
#[unsafe(no_mangle)]
pub extern "C" fn fff_multi_grep_ex(
    fff_handle: InstanceRef<'_>,
    patterns_joined: FfiStr<'_>,
    constraints: FfiStr<'_>,
    max_file_size: u64,
    max_matches_per_file: u32,
    smart_case: bool,
    file_offset: u32,
    page_limit: u32,
    time_budget_ms: u64,
    enforce_time_budget: bool,
    before_context: u32,
    after_context: u32,
    classify_definitions: u8,
) -> *mut FffResult {
    let Some(classify_definitions) = fff::DefinitionMode::from_u8(classify_definitions) else {
        return FffResult::err(
            "classify_definitions must be 0 (off), 1 (classify), 2 (definition_only), or 3 (usage_only)",
        );
    };
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    let Some(patterns_str) = patterns_joined.nonempty() else {
        return FffResult::err("patterns_joined is null or empty");
    };

    let patterns: Vec<&str> = patterns_str.split('\n').collect();
    if patterns.iter().all(|p| p.is_empty()) {
        return FffResult::err("patterns must not be empty");
    }

    let constraints_str = constraints.nonempty();

    inst.with_search_picker(|picker| {
        // Parse constraints from the optional string (e.g. "*.rs /src/")
        let parsed_constraints = constraints_str
            .map(|c| fff::QueryParser::new(fff_query_parser::AiGrepConfig).parse_constraints(c));

        let options = fff::GrepSearchOptions {
            max_file_size: default_if_zero(max_file_size, fff::constants::MAX_FFFILE_SIZE),
            max_matches_per_file: max_matches_per_file as usize,
            smart_case,
            file_offset: file_offset as usize,
            page_limit: default_if_zero(page_limit, 50) as usize,
            time_budget_ms,
            enforce_time_budget,
            before_context: before_context as usize,
            after_context: after_context as usize,
            classify_definitions,
            ..Default::default()
        };

        let result = picker.multi_grep(
            &patterns,
            parsed_constraints.as_deref().unwrap_or_default(),
            &options,
        );
        FffResult::ok_handle(FffGrepResult::from_core(&result, picker).cast())
    })
}

/// Trigger a rescan of the file index.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_scan_files(fff_handle: InstanceRef<'_>) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    // Async: rescan runs on a BG thread, caller returns immediately.
    // Use `fff_is_scanning` / `fff_wait_for_scan` to observe progress.
    match inst.picker.trigger_full_rescan_async(&inst.frecency) {
        Ok(()) => FffResult::ok_empty(),
        Err(e) => FffResult::err(&format!("Failed to trigger rescan: {}", e)),
    }
}

/// Check if a scan is currently in progress.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_is_scanning(fff_handle: InstanceRef<'_>) -> bool {
    let Some(inst) = fff_handle.0 else {
        return false;
    };
    inst.picker
        .read()
        .is_ok_and(|guard| guard.as_ref().is_some_and(FilePicker::is_scan_active))
}

/// Get the picker's base path as a heap C string in `handle`;
/// free it with `fff_free_string`.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_get_base_path(fff_handle: InstanceRef<'_>) -> *mut FffResult {
    with_picker(fff_handle, |picker| {
        FffResult::ok_string(&picker.base_path().to_string_lossy())
    })
}

/// Get scan progress information.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_get_scan_progress(fff_handle: InstanceRef<'_>) -> *mut FffResult {
    with_picker(fff_handle, |picker| {
        let result = Box::into_raw(Box::new(FffScanProgress::from(picker.get_scan_progress())));
        FffResult::ok_handle(result.cast())
    })
}

/// Wait for initial scan to complete.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_wait_for_scan(
    fff_handle: InstanceRef<'_>,
    timeout_ms: u64,
) -> *mut FffResult {
    let Some(FffInstance { picker, .. }) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    let completed = picker.wait_for_scan(Duration::from_millis(timeout_ms));
    FffResult::ok_int(completed as i64)
}

/// Wait for the filesystem walk and post-scan indexing before changing index layers.
/// Returns 1 if the picker is ready, or 0 on timeout.
///
/// # Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_wait_for_indexing_complete(
    fff_handle: InstanceRef<'_>,
    timeout_ms: u64,
) -> *mut FffResult {
    let Some(instance) = fff_handle.0 else {
        return FffResult::missing_instance();
    };
    let completed = instance
        .picker
        .wait_for_indexing_complete(Duration::from_millis(timeout_ms));
    FffResult::ok_int(completed as i64)
}

/// Wait for the background file watcher to be ready.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_wait_for_watcher(
    fff_handle: InstanceRef<'_>,
    timeout_ms: u64,
) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    let completed = inst
        .picker
        .wait_for_watcher(Duration::from_millis(timeout_ms));
    FffResult::ok_int(completed as i64)
}

/// Restart indexing in a new directory.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `new_path` must be a valid null-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn fff_restart_index(
    fff_handle: InstanceRef<'_>,
    new_path: FfiStr<'_>,
) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    let path_str = match new_path.as_str() {
        Some(s) => s,
        None => return FffResult::err("Path is null or invalid UTF-8"),
    };

    let path = PathBuf::from(&path_str);
    if !path.exists() {
        return FffResult::err(&format!("Path does not exist: {}", path_str));
    }

    let canonical_path = match fff::path_utils::canonicalize(&path) {
        Ok(p) => p,
        Err(e) => return FffResult::err(&format!("Failed to canonicalize path: {}", e)),
    };

    let base = canonical_path.to_string_lossy().into_owned();
    let (options, ignore_options) = match with_picker_value(fff_handle, |picker| {
        Ok((
            restart_options(picker, base),
            picker.ignore_options().clone(),
        ))
    }) {
        Ok(options) => options,
        Err(e) => return e,
    };

    match FilePicker::new_with_shared_state_and_ignore_options(
        inst.picker.clone(),
        inst.frecency.clone(),
        options,
        ignore_options,
    ) {
        Ok(()) => FffResult::ok_empty(),
        Err(e) => FffResult::err(&format!("Failed to init file picker: {}", e)),
    }
}

/// Refresh git status cache.
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_refresh_git_status(fff_handle: InstanceRef<'_>) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    match inst.picker.refresh_git_status(&inst.frecency) {
        Ok(count) => FffResult::ok_int(count as i64),
        Err(e) => FffResult::err(&format!("Failed to refresh git status: {}", e)),
    }
}

/// Track query completion for smart suggestions.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`.
/// * `query` and `file_path` must be valid null-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub extern "C" fn fff_track_query(
    fff_handle: InstanceRef<'_>,
    query: FfiStr<'_>,
    file_path: FfiStr<'_>,
) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    let query_str = match query.as_str() {
        Some(s) => s,
        None => return FffResult::err("Query is null or invalid UTF-8"),
    };

    let path_str = match file_path.as_str() {
        Some(s) => s,
        None => return FffResult::err("File path is null or invalid UTF-8"),
    };

    let file_path = match fff::path_utils::canonicalize(path_str) {
        Ok(p) => p,
        Err(e) => return FffResult::err(&format!("Failed to canonicalize path: {}", e)),
    };

    let (project_path, file_path) = {
        let guard = match inst.picker.read() {
            Ok(g) => g,
            Err(_) => return FffResult::ok_int(0),
        };
        match guard.as_ref() {
            Some(p) => (
                p.shared_base_path().to_path_buf(),
                p.shared_path_for(&file_path).unwrap_or(file_path),
            ),
            None => return FffResult::ok_int(0),
        }
    };

    let mut qt_guard = match inst.query_tracker.write() {
        Ok(q) => q,
        Err(_) => return FffResult::ok_int(0),
    };

    if let Some(ref mut tracker) = *qt_guard
        && let Err(e) = tracker.track_query_completion(query_str, &project_path, &file_path)
    {
        return FffResult::err(&format!("Failed to track query: {}", e));
    }

    FffResult::ok_int(1)
}

/// Get historical query by offset (0 = most recent).
///
/// ## Safety
/// `fff_handle` must be a valid instance pointer from `fff_create_instance`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_get_historical_query(
    fff_handle: InstanceRef<'_>,
    offset: u64,
) -> *mut FffResult {
    let Some(inst) = fff_handle.0 else {
        return FffResult::missing_instance();
    };

    let project_path = {
        let guard = match inst.picker.read() {
            Ok(g) => g,
            Err(_) => return FffResult::ok_empty(),
        };
        match guard.as_ref() {
            Some(p) => p.shared_base_path().to_path_buf(),
            None => return FffResult::ok_empty(),
        }
    };

    let qt_guard = match inst.query_tracker.read() {
        Ok(q) => q,
        Err(_) => return FffResult::ok_empty(),
    };

    let tracker = match qt_guard.as_ref() {
        Some(t) => t,
        None => return FffResult::ok_empty(),
    };

    match tracker.get_historical_query(&project_path, offset as usize) {
        Ok(Some(query)) => FffResult::ok_string(&query),
        Ok(None) => FffResult::ok_empty(),
        Err(e) => FffResult::err(&format!("Failed to get historical query: {}", e)),
    }
}

/// Get health check information.
///
/// ## Safety
/// * `fff_handle` must be a valid instance pointer from `fff_create_instance`, or null for
///   a limited health check (version + git only).
/// * `test_path` can be null or a valid null-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub extern "C" fn fff_health_check(
    fff_handle: InstanceRef<'_>,
    test_path: FfiStr<'_>,
) -> *mut FffResult {
    let test_path = test_path
        .nonempty()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    let mut health = serde_json::Map::new();
    health.insert(
        "version".to_string(),
        serde_json::Value::String(env!("CARGO_PKG_VERSION").to_string()),
    );

    // Git info
    let mut git_info = serde_json::Map::new();
    let git_version = git2::Version::get();
    let (major, minor, rev) = git_version.libgit2_version();
    git_info.insert(
        "libgit2_version".to_string(),
        serde_json::Value::String(format!("{}.{}.{}", major, minor, rev)),
    );

    match git2::Repository::discover(&test_path) {
        Ok(repo) => {
            git_info.insert("available".to_string(), serde_json::Value::Bool(true));
            git_info.insert(
                "repository_found".to_string(),
                serde_json::Value::Bool(true),
            );
            if let Some(workdir) = repo.workdir() {
                git_info.insert(
                    "workdir".to_string(),
                    serde_json::Value::String(workdir.to_string_lossy().to_string()),
                );
            }
        }
        Err(e) => {
            git_info.insert("available".to_string(), serde_json::Value::Bool(true));
            git_info.insert(
                "repository_found".to_string(),
                serde_json::Value::Bool(false),
            );
            git_info.insert(
                "error".to_string(),
                serde_json::Value::String(e.message().to_string()),
            );
        }
    }
    health.insert("git".to_string(), serde_json::Value::Object(git_info));

    let inst = fff_handle.0;

    // File picker info
    let mut picker_info = serde_json::Map::new();
    if let Some(inst) = inst {
        match inst.picker.read() {
            Ok(guard) => {
                if let Some(ref picker) = *guard {
                    picker_info.insert("initialized".to_string(), serde_json::Value::Bool(true));
                    picker_info.insert(
                        "base_path".to_string(),
                        serde_json::Value::String(picker.base_path().to_string_lossy().to_string()),
                    );
                    picker_info.insert(
                        "is_scanning".to_string(),
                        serde_json::Value::Bool(picker.is_scan_active()),
                    );
                    let progress = picker.get_scan_progress();
                    picker_info.insert(
                        "indexed_files".to_string(),
                        serde_json::Value::Number(progress.scanned_files_count.into()),
                    );
                } else {
                    picker_info.insert("initialized".to_string(), serde_json::Value::Bool(false));
                }
            }
            Err(_) => {
                picker_info.insert("initialized".to_string(), serde_json::Value::Bool(false));
                picker_info.insert(
                    "error".to_string(),
                    serde_json::Value::String("Failed to acquire lock".to_string()),
                );
            }
        }
    } else {
        picker_info.insert("initialized".to_string(), serde_json::Value::Bool(false));
    }
    health.insert(
        "file_picker".to_string(),
        serde_json::Value::Object(picker_info),
    );

    // Frecency info
    let mut frecency_info = serde_json::Map::new();
    if let Some(inst) = inst {
        match inst.frecency.read() {
            Ok(guard) => {
                frecency_info.insert(
                    "initialized".to_string(),
                    serde_json::Value::Bool(guard.is_some()),
                );
                if let Some(ref frecency) = *guard
                    && let Ok(health_data) = frecency.get_health()
                {
                    let mut db_health = serde_json::Map::new();
                    db_health.insert(
                        "path".to_string(),
                        serde_json::Value::String(health_data.path),
                    );
                    db_health.insert(
                        "disk_size".to_string(),
                        serde_json::Value::Number(health_data.disk_size.into()),
                    );
                    frecency_info.insert(
                        "db_healthcheck".to_string(),
                        serde_json::Value::Object(db_health),
                    );
                }
            }
            Err(_) => {
                frecency_info.insert("initialized".to_string(), serde_json::Value::Bool(false));
            }
        }
    } else {
        frecency_info.insert("initialized".to_string(), serde_json::Value::Bool(false));
    }
    health.insert(
        "frecency".to_string(),
        serde_json::Value::Object(frecency_info),
    );

    // Query tracker info
    let mut query_info = serde_json::Map::new();
    if let Some(inst) = inst {
        match inst.query_tracker.read() {
            Ok(guard) => {
                query_info.insert(
                    "initialized".to_string(),
                    serde_json::Value::Bool(guard.is_some()),
                );
                if let Some(ref tracker) = *guard
                    && let Ok(health_data) = tracker.get_health()
                {
                    let mut db_health = serde_json::Map::new();
                    db_health.insert(
                        "path".to_string(),
                        serde_json::Value::String(health_data.path),
                    );
                    db_health.insert(
                        "disk_size".to_string(),
                        serde_json::Value::Number(health_data.disk_size.into()),
                    );
                    query_info.insert(
                        "db_healthcheck".to_string(),
                        serde_json::Value::Object(db_health),
                    );
                }
            }
            Err(_) => {
                query_info.insert("initialized".to_string(), serde_json::Value::Bool(false));
            }
        }
    } else {
        query_info.insert("initialized".to_string(), serde_json::Value::Bool(false));
    }
    health.insert(
        "query_tracker".to_string(),
        serde_json::Value::Object(query_info),
    );

    match serde_json::to_string(&health) {
        Ok(json) => FffResult::ok_string(&json),
        Err(e) => FffResult::err(&format!("Failed to serialize health check: {}", e)),
    }
}

/// Free a search result returned by `fff_search`: the struct, its `items`
/// and `scores` arrays, and every string within.
///
/// ## Safety
/// `result` must be a valid pointer previously returned via `FffResult.handle`
/// from `fff_search`, or null (no-op).
#[unsafe(no_mangle)]
pub extern "C" fn fff_free_search_result(result: Option<Box<Owned<FffSearchResult>>>) {
    drop(result);
}

/// Pointer to the `index`-th `FffFileItem`; null if `result` is null or
/// `index >= count`. Valid until the search result is freed.
///
/// ## Safety
/// `result` must be a valid `FffSearchResult` pointer from `fff_search`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search_result_get_item(
    result: Option<&FffSearchResult>,
    index: u32,
) -> *const FffFileItem {
    result.map_or(std::ptr::null(), |r| {
        accessors::element_at(r.items, r.count, index)
    })
}

/// Pointer to the `index`-th `FffScore`; null if `result` is null or
/// `index >= count`. Valid until the search result is freed.
///
/// ## Safety
/// `result` must be a valid `FffSearchResult` pointer from `fff_search`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search_result_get_score(
    result: Option<&FffSearchResult>,
    index: u32,
) -> *const FffScore {
    result.map_or(std::ptr::null(), |r| {
        accessors::element_at(r.scores, r.count, index)
    })
}

/// Free a grep result returned by `fff_live_grep` or `fff_multi_grep`:
/// the struct, its `items` array, and all strings/ranges/context within.
///
/// ## Safety
/// `result` must be a valid pointer previously returned via `FffResult.handle`
/// from `fff_live_grep` or `fff_multi_grep`, or null (no-op).
#[unsafe(no_mangle)]
pub extern "C" fn fff_free_grep_result(result: Option<Box<Owned<FffGrepResult>>>) {
    drop(result);
}

/// Pointer to the `index`-th `FffGrepMatch`; null if `result` is null or
/// `index >= count`. Valid until the grep result is freed.
///
/// ## Safety
/// `result` must be a valid `FffGrepResult` pointer from `fff_live_grep` or `fff_multi_grep`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_match(
    result: Option<&FffGrepResult>,
    index: u32,
) -> *const FffGrepMatch {
    result.map_or(std::ptr::null(), |r| {
        accessors::element_at(r.items, r.count, index)
    })
}

/// Free a scan progress result returned by `fff_get_scan_progress`.
///
/// ## Safety
/// `result` must be a valid pointer previously returned via `FffResult.handle`
/// from `fff_get_scan_progress`, or null (no-op).
#[unsafe(no_mangle)]
pub extern "C" fn fff_free_scan_progress(result: Option<Box<FffScanProgress>>) {
    drop(result);
}

/// Offset a pointer by `byte_offset` bytes (FFI array iteration helper).
/// Returns null if `base` is null.
///
/// ## Safety
/// The resulting pointer must be within the bounds of the original allocation.
#[unsafe(no_mangle)]
pub extern "C" fn fff_ptr_offset(base: *const c_void, byte_offset: usize) -> *const c_void {
    if base.is_null() {
        return std::ptr::null();
    }
    base.wrapping_byte_add(byte_offset)
}

/// Free a result envelope returned by any `fff_*` function.
/// This releases the error message. Release the `handle` payload separately
/// with the matching function (`fff_destroy`, `fff_free_search_result`, etc.).
///
/// ## Safety
/// `result_ptr` must be a valid pointer returned by a `fff_*` function.
#[unsafe(no_mangle)]
pub extern "C" fn fff_free_result(result_ptr: Option<Box<Owned<FffResult>>>) {
    drop(result_ptr);
}

/// Free a standalone string returned in `FffResult.handle`.
///
/// ## Safety
/// Pass null or the original string once. Strings inside results belong to those results.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_free_string(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: standalone strings come from CString::into_raw in FffResult::ok_string.
        drop(unsafe { CString::from_raw(s) });
    }
}

// ---------------------------------------------------------------------------
// Directory search: free and accessor functions
// ---------------------------------------------------------------------------

/// Free a directory search result returned by `fff_search_directories`.
///
/// ## Safety
/// `result` must be a valid pointer previously returned via `FffResult.handle`
/// from `fff_search_directories`, or null (no-op).
#[unsafe(no_mangle)]
pub extern "C" fn fff_free_dir_search_result(result: Option<Box<Owned<FffDirSearchResult>>>) {
    drop(result);
}

/// Get a pointer to the `index`-th `FffDirItem` in a directory search result.
///
/// ## Safety
/// `result` must be a valid `FffDirSearchResult` pointer from `fff_search_directories`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_dir_search_result_get_item(
    result: Option<&FffDirSearchResult>,
    index: u32,
) -> *const FffDirItem {
    result.map_or(std::ptr::null(), |r| {
        accessors::element_at(r.items, r.count, index)
    })
}

/// Get a pointer to the `index`-th `FffScore` in a directory search result.
///
/// ## Safety
/// `result` must be a valid `FffDirSearchResult` pointer from `fff_search_directories`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_dir_search_result_get_score(
    result: Option<&FffDirSearchResult>,
    index: u32,
) -> *const FffScore {
    result.map_or(std::ptr::null(), |r| {
        accessors::element_at(r.scores, r.count, index)
    })
}

// ---------------------------------------------------------------------------
// Mixed search: free and accessor functions
// ---------------------------------------------------------------------------

/// Free a mixed search result returned by `fff_search_mixed`.
///
/// ## Safety
/// `result` must be a valid pointer previously returned via `FffResult.handle`
/// from `fff_search_mixed`, or null (no-op).
#[unsafe(no_mangle)]
pub extern "C" fn fff_free_mixed_search_result(result: Option<Box<Owned<FffMixedSearchResult>>>) {
    drop(result);
}

/// Get a pointer to the `index`-th `FffMixedItem` in a mixed search result.
///
/// ## Safety
/// `result` must be a valid `FffMixedSearchResult` pointer from `fff_search_mixed`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_mixed_search_result_get_item(
    result: Option<&FffMixedSearchResult>,
    index: u32,
) -> *const FffMixedItem {
    result.map_or(std::ptr::null(), |r| {
        accessors::element_at(r.items, r.count, index)
    })
}

/// Get a pointer to the `index`-th `FffScore` in a mixed search result.
///
/// ## Safety
/// `result` must be a valid `FffMixedSearchResult` pointer from `fff_search_mixed`.
#[unsafe(no_mangle)]
pub extern "C" fn fff_mixed_search_result_get_score(
    result: Option<&FffMixedSearchResult>,
    index: u32,
) -> *const FffScore {
    result.map_or(std::ptr::null(), |r| {
        accessors::element_at(r.scores, r.count, index)
    })
}

impl FffInstance {
    fn with_search_picker(
        &self,
        search: impl FnOnce(&FilePicker) -> *mut FffResult,
    ) -> *mut FffResult {
        let guard = match self.picker.read() {
            Ok(g) => g,
            Err(e) => return FffResult::err(&format!("Failed to acquire file picker lock: {e}")),
        };
        match guard.as_ref() {
            Some(picker) => search(picker),
            None => FffResult::err("File picker not initialized. Call fff_create_instance first."),
        }
    }
}

enum SearchKind {
    Files(i32, u32),
    Mixed(i32, u32),
    Directories,
    Glob,
}

fn search(
    handle: InstanceRef<'_>,
    query: FfiStr<'_>,
    current_file: FfiStr<'_>,
    max_threads: u32,
    page_index: u32,
    page_size: u32,
    kind: SearchKind,
) -> *mut FffResult {
    let Some(inst) = handle.0 else {
        return FffResult::missing_instance();
    };
    let query = match query.as_str() {
        None | Some("") if matches!(kind, SearchKind::Glob) => {
            return FffResult::err("Pattern is null, empty, or invalid UTF-8");
        }
        None => return FffResult::err("Query is null or invalid UTF-8"),
        Some(query) => query,
    };
    let current_file = current_file.nonempty();
    inst.with_search_picker(|picker| {
        let mut options = FuzzySearchOptions {
            max_threads: max_threads as usize,
            current_file,
            project_path: Some(picker.shared_base_path()),
            combo_boost_score_multiplier: 0,
            min_combo_count: 0,
            pagination: PaginationArgs {
                offset: page_index as usize,
                limit: default_if_zero(page_size, 100) as usize,
            },
        };
        let handle = match kind {
            SearchKind::Glob => {
                let result = picker.glob(query, options);
                FffSearchResult::from_core(&result, picker).cast()
            }
            SearchKind::Directories => {
                let parsed = QueryParser::new(fff_query_parser::DirSearchConfig).parse(query);
                let result = picker.fuzzy_search_directories(&parsed, options);
                FffDirSearchResult::from_core(&result, picker).cast()
            }
            SearchKind::Files(boost, min) | SearchKind::Mixed(boost, min) => {
                options.combo_boost_score_multiplier = default_if_zero(boost, 100);
                options.min_combo_count = default_if_zero(min, 3);
                let Ok(tracker) = inst.query_tracker.read() else {
                    return FffResult::err("Failed to acquire query tracker lock");
                };
                if matches!(kind, SearchKind::Mixed(..)) {
                    let parsed = QueryParser::new(fff_query_parser::MixedSearchConfig).parse(query);
                    let result = picker.fuzzy_search_mixed(&parsed, tracker.as_ref(), options);
                    drop(tracker);
                    FffMixedSearchResult::from_core(&result, picker).cast()
                } else {
                    let parsed = QueryParser::default().parse(query);
                    let result = picker.fuzzy_search(&parsed, tracker.as_ref(), options);
                    drop(tracker);
                    FffSearchResult::from_core(&result, picker).cast()
                }
            }
        };
        FffResult::ok_handle(handle)
    })
}

fn restart_options(picker: &FilePicker, base_path: String) -> fff::FilePickerOptions {
    fff::FilePickerOptions {
        base_path,
        enable_mmap_cache: picker.has_mmap_cache(),
        enable_content_indexing: picker.has_content_indexing(),
        watch: picker.has_watcher(),
        mode: picker.mode(),
        enable_fs_root_scanning: picker.fs_root_scanning_enabled(),
        enable_home_dir_scanning: picker.home_dir_scanning_enabled(),
        follow_symlinks: picker.follows_symlinks(),
        git_recency: picker.git_recency_config(),
        cache_budget: picker.has_explicit_cache_budget().then(|| {
            let budget = picker.cache_budget();
            fff::ContentCacheBudget {
                max_files: budget.max_files,
                max_bytes: budget.max_bytes,
                max_file_size: budget.max_file_size,
                ..Default::default()
            }
        }),
    }
}

fn default_if_zero<T: PartialEq + From<u8>>(val: T, default: T) -> T {
    if val == T::from(0) { default } else { val }
}

fn grep_mode_from_u8(mode: u8) -> fff::GrepMode {
    match mode {
        1 => fff::GrepMode::Regex,
        2 => fff::GrepMode::Fuzzy,
        _ => fff::GrepMode::PlainText,
    }
}

fn with_picker(
    fff_handle: InstanceRef<'_>,
    f: impl FnOnce(&FilePicker) -> *mut FffResult,
) -> *mut FffResult {
    match with_picker_value(fff_handle, |picker| Ok(f(picker))) {
        Ok(r) | Err(r) => r,
    }
}

fn with_picker_value<T>(
    fff_handle: InstanceRef<'_>,
    f: impl FnOnce(&FilePicker) -> Result<T, *mut FffResult>,
) -> Result<T, *mut FffResult> {
    let inst = fff_handle.0.ok_or_else(FffResult::missing_instance)?;
    let guard = inst
        .picker
        .read()
        .map_err(|e| FffResult::err(&format!("Failed to acquire file picker lock: {}", e)))?;
    match guard.as_ref() {
        Some(picker) => f(picker),
        None => Err(FffResult::err("File picker not initialized")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn restart_preserves_explicit_cache_limits_but_starts_empty() {
        let auto = FilePicker::new(Default::default()).unwrap();
        assert!(restart_options(&auto, ".".into()).cache_budget.is_none());

        let picker = FilePicker::new(fff::FilePickerOptions {
            cache_budget: fff::ContentCacheBudget::from_overrides(2, 8192, 4096),
            enable_mmap_cache: true,
            enable_content_indexing: true,
            follow_symlinks: true,
            enable_home_dir_scanning: true,
            enable_fs_root_scanning: true,
            mode: FFFMode::Ai,
            git_recency: fff::GitRecencyConfig {
                max_commits: 2,
                ..Default::default()
            },
            watch: false,
            ..Default::default()
        })
        .unwrap();
        let old = picker.cache_budget();
        old.cached_count.store(1, Ordering::Relaxed);
        old.cached_bytes.store(512, Ordering::Relaxed);
        let options = restart_options(&picker, "other".into());
        assert_eq!(options.base_path, "other");
        assert!(options.enable_mmap_cache && options.enable_content_indexing);
        assert!(options.enable_home_dir_scanning && options.enable_fs_root_scanning);
        assert_eq!(options.mode, FFFMode::Ai);
        assert_eq!(options.git_recency.max_commits, 2);
        assert!(options.follow_symlinks && !options.watch);
        let new = options.cache_budget.unwrap();
        assert_eq!(
            (new.max_files, new.max_bytes, new.max_file_size),
            (2, 8192, 4096)
        );
        assert_eq!(new.cached_count.load(Ordering::Relaxed), 0);
        assert_eq!(new.cached_bytes.load(Ordering::Relaxed), 0);
    }
}
