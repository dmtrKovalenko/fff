//! Stable accessor functions for `fff-c` FFI struct fields: a named API so
//! FFI callers (Emacs Lisp, Python `ctypes`, etc.) don't hardcode struct byte
//! offsets that break silently on layout changes. For array iteration use
//! `fff_search_result_get_item` / `fff_grep_result_get_match` in `lib.rs`.

use std::ffi::c_char;
use std::ptr;

use crate::ffi_types::{
    FffFileItem, FffGrepMatch, FffGrepResult, FffMatchRange, FffResult, FffScore, FffSearchResult,
};

// ── FffResult ────────────────────────────────────────────────────────────────

/// Returns whether the operation completed successfully. Returns `false` if `result` is null.
///
/// ## Safety
/// `result` must be a valid `FffResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_result_get_success(result: Option<&FffResult>) -> bool {
    result.is_some_and(|result| result.success)
}

/// Returns the operation error message, or null when there is no error or `result` is null.
///
/// Do not free the returned pointer. It remains valid until `fff_free_result` is called.
///
/// ## Safety
/// `result` must be a valid `FffResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_result_get_error(result: Option<&FffResult>) -> *const c_char {
    result.map_or(ptr::null(), |result| result.error)
}

/// Returns the result payload handle, or null if `result` is null.
///
/// ## Safety
/// `result` must be a valid `FffResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_result_get_handle(result: Option<&FffResult>) -> *mut std::ffi::c_void {
    result.map_or(ptr::null_mut(), |result| result.handle)
}

/// Returns the result integer payload. Returns `0` if `result` is null.
///
/// ## Safety
/// `result` must be a valid `FffResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_result_get_int_value(result: Option<&FffResult>) -> i64 {
    result.map_or(0, |result| result.int_value)
}

// ── FffFileItem ──────────────────────────────────────────────────────────────

/// Relative path of a file item (e.g. `"src/main.rs"`); null if `item` is null. Do not free.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_relative_path(item: Option<&FffFileItem>) -> *const c_char {
    item.map_or(ptr::null(), |item| item.relative_path)
}

/// File-name component of a file item (e.g. `"main.rs"`); null if `item` is null. Do not free.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_file_name(item: Option<&FffFileItem>) -> *const c_char {
    item.map_or(ptr::null(), |item| item.file_name)
}

/// Git status string of a file item (e.g. `"M "`, `"??"`); null if git is unavailable,
/// the file is untracked, or `item` is null. Do not free.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_git_status(item: Option<&FffFileItem>) -> *const c_char {
    item.map_or(ptr::null(), |item| item.git_status)
}

/// File size in bytes; `0` if `item` is null.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_size(item: Option<&FffFileItem>) -> u64 {
    item.map_or(0, |item| item.size)
}

/// Last-modified time as seconds since the UNIX epoch; `0` if `item` is null.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_modified(item: Option<&FffFileItem>) -> u64 {
    item.map_or(0, |item| item.modified)
}

/// Combined frecency score; `0` if `item` is null.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_total_frecency_score(item: Option<&FffFileItem>) -> i64 {
    item.map_or(0, |item| item.total_frecency_score)
}

/// Access-based frecency score; `0` if `item` is null.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_access_frecency_score(item: Option<&FffFileItem>) -> i64 {
    item.map_or(0, |item| item.access_frecency_score)
}

/// Modification-based frecency score; `0` if `item` is null.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_modification_frecency_score(item: Option<&FffFileItem>) -> i64 {
    item.map_or(0, |item| item.modification_frecency_score)
}

/// `true` if the file was detected as binary; `false` if `item` is null.
///
/// ## Safety
/// `item` must be a valid `FffFileItem` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_file_item_get_is_binary(item: Option<&FffFileItem>) -> bool {
    item.is_some_and(|item| item.is_binary)
}

// ── FffGrepMatch ─────────────────────────────────────────────────────────────

/// Relative path of the file containing this grep match; null if `m` is null. Do not free.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_relative_path(m: Option<&FffGrepMatch>) -> *const c_char {
    m.map_or(ptr::null(), |m| m.relative_path)
}

/// File-name component of the file containing this grep match; null if `m` is null. Do not free.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_file_name(m: Option<&FffGrepMatch>) -> *const c_char {
    m.map_or(ptr::null(), |m| m.file_name)
}

/// Git status string of the matched file (e.g. `"M "`, `"??"`); null if git is unavailable,
/// the file is untracked, or `m` is null. Do not free.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_git_status(m: Option<&FffGrepMatch>) -> *const c_char {
    m.map_or(ptr::null(), |m| m.git_status)
}

/// Full text content of the matched line; null if `m` is null. Do not free.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_line_content(m: Option<&FffGrepMatch>) -> *const c_char {
    m.map_or(ptr::null(), |m| m.line_content)
}

/// 1-based line number of the match within its file; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_line_number(m: Option<&FffGrepMatch>) -> u64 {
    m.map_or(0, |m| m.line_number)
}

/// 0-based column of the match start within its line; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_col(m: Option<&FffGrepMatch>) -> u32 {
    m.map_or(0, |m| m.col)
}

/// Byte offset of the match start from the beginning of the file; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_byte_offset(m: Option<&FffGrepMatch>) -> u64 {
    m.map_or(0, |m| m.byte_offset)
}

/// File size in bytes of the matched file; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_size(m: Option<&FffGrepMatch>) -> u64 {
    m.map_or(0, |m| m.size)
}

/// Combined frecency score of the matched file; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_total_frecency_score(m: Option<&FffGrepMatch>) -> i64 {
    m.map_or(0, |m| m.total_frecency_score)
}

/// Access-based frecency score of the matched file; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_access_frecency_score(m: Option<&FffGrepMatch>) -> i64 {
    m.map_or(0, |m| m.access_frecency_score)
}

/// Modification-based frecency score of the matched file; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_modification_frecency_score(m: Option<&FffGrepMatch>) -> i64 {
    m.map_or(0, |m| m.modification_frecency_score)
}

/// Last-modified time of the matched file as seconds since the UNIX epoch; `0` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_modified(m: Option<&FffGrepMatch>) -> u64 {
    m.map_or(0, |m| m.modified)
}

/// Number of highlight ranges in this match; `0` if `m` is null.
/// Use with [`fff_grep_match_get_match_range`] to iterate the highlight spans.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_match_ranges_count(m: Option<&FffGrepMatch>) -> u32 {
    m.map_or(0, |m| m.match_ranges_count)
}

/// Pointer to the `index`-th [`FffMatchRange`] highlight span; null if `m` is null,
/// `index >= match_ranges_count`, or the ranges array is null. Valid until the owning `FffGrepResult` is freed; do not free.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_match_range(
    m: Option<&FffGrepMatch>,
    index: u32,
) -> *const FffMatchRange {
    m.map_or(ptr::null(), |m| {
        element_at(m.match_ranges, m.match_ranges_count, index)
    })
}

/// Number of context lines captured before the match; `0` if `m` is null.
/// Use with [`fff_grep_match_get_context_before`] to read each line.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_context_before_count(m: Option<&FffGrepMatch>) -> u32 {
    m.map_or(0, |m| m.context_before_count)
}

/// The `index`-th context line before the match; null if `m` is null,
/// `index >= context_before_count`, or the context array is null. Do not free.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_grep_match_get_context_before(
    m: Option<&FffGrepMatch>,
    index: u32,
) -> *const c_char {
    let Some(m) = m else { return ptr::null() };
    let line = element_at(m.context_before, m.context_before_count, index);
    unsafe { line.as_ref() }.map_or(ptr::null(), |s| *s)
}

/// Number of context lines captured after the match; `0` if `m` is null.
/// Use with [`fff_grep_match_get_context_after`] to read each line.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_context_after_count(m: Option<&FffGrepMatch>) -> u32 {
    m.map_or(0, |m| m.context_after_count)
}

/// The `index`-th context line after the match; null if `m` is null,
/// `index >= context_after_count`, or the context array is null. Do not free.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fff_grep_match_get_context_after(
    m: Option<&FffGrepMatch>,
    index: u32,
) -> *const c_char {
    let Some(m) = m else { return ptr::null() };
    let line = element_at(m.context_after, m.context_after_count, index);
    unsafe { line.as_ref() }.map_or(ptr::null(), |s| *s)
}

/// Fuzzy match score; `0` if `m` is null or no fuzzy score is present.
/// Always check [`fff_grep_match_get_has_fuzzy_score`] first; `0` is ambiguous without that flag.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_fuzzy_score(m: Option<&FffGrepMatch>) -> u16 {
    m.map_or(0, |m| m.fuzzy_score)
}

/// `true` if this match carries a valid fuzzy score; `false` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_has_fuzzy_score(m: Option<&FffGrepMatch>) -> bool {
    m.is_some_and(|m| m.has_fuzzy_score)
}

/// `true` if the match was identified as a symbol definition; `false` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_is_definition(m: Option<&FffGrepMatch>) -> bool {
    m.is_some_and(|m| m.is_definition)
}

/// `true` if the matched file was detected as binary; `false` if `m` is null.
///
/// ## Safety
/// `m` must be a valid `FffGrepMatch` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_match_get_is_binary(m: Option<&FffGrepMatch>) -> bool {
    m.is_some_and(|m| m.is_binary)
}

// ── FffScore ─────────────────────────────────────────────────────────────────

/// Final combined score used for ranking. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_total(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.total)
}

/// Raw fuzzy match score before bonuses and penalties. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_base_score(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.base_score)
}

/// Bonus for matching the file name rather than only the path. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_filename_bonus(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.filename_bonus)
}

/// Bonus for special file names (e.g. `README`, `main.rs`). Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_special_filename_bonus(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.special_filename_bonus)
}

/// Boost from the frecency database. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_frecency_boost(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.frecency_boost)
}

/// Penalty based on directory distance from the current file. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_distance_penalty(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.distance_penalty)
}

/// Penalty applied to the currently open file. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_current_file_penalty(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.current_file_penalty)
}

/// Boost when several scoring signals agree. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_combo_match_boost(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.combo_match_boost)
}

/// Bonus for query segments aligning with path segments. Returns `0` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_path_alignment_bonus(s: Option<&FffScore>) -> i32 {
    s.map_or(0, |s| s.path_alignment_bonus)
}

/// `true` if the query matched the file name or directory exactly; `false` if `s` is null.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_exact_match(s: Option<&FffScore>) -> bool {
    s.is_some_and(|s| s.exact_match)
}

/// Match type label (e.g. `"exact_filename"`, `"fuzzy_path"`); null if `s` is null. Do not free.
///
/// ## Safety
/// `s` must be a valid `FffScore` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_score_get_match_type(s: Option<&FffScore>) -> *const c_char {
    s.map_or(ptr::null(), |s| s.match_type)
}

// ── FffSearchResult ──────────────────────────────────────────────────────────

/// Number of items in the result; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffSearchResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search_result_get_count(r: Option<&FffSearchResult>) -> u32 {
    r.map_or(0, |r| r.count)
}

/// Total number of files that matched before truncation to the page size; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffSearchResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search_result_get_total_matched(r: Option<&FffSearchResult>) -> u32 {
    r.map_or(0, |r| r.total_matched)
}

/// Total number of indexed files considered during search; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffSearchResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_search_result_get_total_files(r: Option<&FffSearchResult>) -> u32 {
    r.map_or(0, |r| r.total_files)
}

// ── FffGrepResult ─────────────────────────────────────────────────────────────

/// Number of matches in the result; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffGrepResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_count(r: Option<&FffGrepResult>) -> u32 {
    r.map_or(0, |r| r.count)
}

/// Total number of matches found across all pages; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffGrepResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_total_matched(r: Option<&FffGrepResult>) -> u32 {
    r.map_or(0, |r| r.total_matched)
}

/// Number of files actually opened and searched in this call; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffGrepResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_total_files_searched(r: Option<&FffGrepResult>) -> u32 {
    r.map_or(0, |r| r.total_files_searched)
}

/// Total number of indexed files before any filtering; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffGrepResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_total_files(r: Option<&FffGrepResult>) -> u32 {
    r.map_or(0, |r| r.total_files)
}

/// Number of files eligible for search after path/type filtering; `0` if `r` is null.
///
/// ## Safety
/// `r` must be a valid `FffGrepResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_filtered_file_count(r: Option<&FffGrepResult>) -> u32 {
    r.map_or(0, |r| r.filtered_file_count)
}

/// File offset for the next page; `0` if all files have been searched or `r` is null.
/// Pass as `file_offset` to a subsequent `fff_live_grep`/`fff_multi_grep` call to continue pagination.
///
/// ## Safety
/// `r` must be a valid `FffGrepResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_next_file_offset(r: Option<&FffGrepResult>) -> u32 {
    r.map_or(0, |r| r.next_file_offset)
}

/// Regex compilation error string if the engine fell back to literal matching;
/// null if there was no error or `r` is null. Do not free.
///
/// ## Safety
/// `r` must be a valid `FffGrepResult` pointer or null.
#[unsafe(no_mangle)]
pub extern "C" fn fff_grep_result_get_regex_fallback_error(
    r: Option<&FffGrepResult>,
) -> *const c_char {
    r.map_or(ptr::null(), |r| r.regex_fallback_error)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

pub(super) fn element_at<T>(items: *const T, count: u32, index: u32) -> *const T {
    if index >= count || items.is_null() {
        ptr::null()
    } else {
        items.wrapping_add(index as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::ptr;

    // ── helpers ──────────────────────────────────────────────────────────────

    fn make_file_item(path: &CStr, name: &CStr) -> FffFileItem {
        FffFileItem {
            relative_path: path.as_ptr().cast_mut(),
            file_name: name.as_ptr().cast_mut(),
            git_status: ptr::null_mut(),
            size: 1024,
            modified: 1_700_000_000,
            access_frecency_score: 10,
            modification_frecency_score: 20,
            total_frecency_score: 30,
            is_binary: false,
        }
    }

    fn make_grep_match(path: &CStr, line: &CStr) -> FffGrepMatch {
        FffGrepMatch {
            relative_path: path.as_ptr().cast_mut(),
            file_name: c"file.rs".as_ptr().cast_mut(),
            git_status: ptr::null_mut(),
            line_content: line.as_ptr().cast_mut(),
            match_ranges: ptr::null_mut(),
            context_before: ptr::null_mut(),
            context_after: ptr::null_mut(),
            size: 512,
            modified: 1_600_000_000,
            total_frecency_score: 5,
            access_frecency_score: 6,
            modification_frecency_score: 7,
            line_number: 42,
            byte_offset: 100,
            col: 8,
            match_ranges_count: 0,
            context_before_count: 0,
            context_after_count: 0,
            fuzzy_score: 0,
            has_fuzzy_score: false,
            is_binary: false,
            is_definition: true,
        }
    }

    fn make_search_result(count: u32, total: u32, files: u32) -> FffSearchResult {
        FffSearchResult {
            items: ptr::null_mut(),
            scores: ptr::null_mut(),
            count,
            total_matched: total,
            total_files: files,
            location: Default::default(),
        }
    }

    fn make_grep_result() -> FffGrepResult {
        FffGrepResult {
            items: ptr::null_mut(),
            count: 3,
            total_matched: 10,
            total_files_searched: 50,
            total_files: 200,
            filtered_file_count: 80,
            next_file_offset: 51,
            regex_fallback_error: ptr::null_mut(),
        }
    }

    // ── null-guard tests: every function returns its zero-value on NULL ───────

    #[test]
    fn null_file_item_returns_null_or_zero() {
        let null = None;
        assert!(fff_file_item_get_relative_path(null).is_null());
        assert!(fff_file_item_get_file_name(null).is_null());
        assert!(fff_file_item_get_git_status(null).is_null());
        assert_eq!(fff_file_item_get_size(null), 0);
        assert_eq!(fff_file_item_get_modified(null), 0);
        assert_eq!(fff_file_item_get_access_frecency_score(null), 0);
        assert_eq!(fff_file_item_get_modification_frecency_score(null), 0);
        assert_eq!(fff_file_item_get_total_frecency_score(null), 0);
        assert!(!fff_file_item_get_is_binary(null));
    }

    #[test]
    fn null_grep_match_returns_null_or_zero() {
        let null = None;
        assert!(fff_grep_match_get_relative_path(null).is_null());
        assert!(fff_grep_match_get_file_name(null).is_null());
        assert!(fff_grep_match_get_git_status(null).is_null());
        assert!(fff_grep_match_get_line_content(null).is_null());
        assert_eq!(fff_grep_match_get_line_number(null), 0);
        assert_eq!(fff_grep_match_get_byte_offset(null), 0);
        assert_eq!(fff_grep_match_get_col(null), 0);
        assert_eq!(fff_grep_match_get_size(null), 0);
        assert_eq!(fff_grep_match_get_modified(null), 0);
        assert_eq!(fff_grep_match_get_total_frecency_score(null), 0);
        assert_eq!(fff_grep_match_get_access_frecency_score(null), 0);
        assert_eq!(fff_grep_match_get_modification_frecency_score(null), 0);
        assert_eq!(fff_grep_match_get_match_ranges_count(null), 0);
        assert_eq!(fff_grep_match_get_context_before_count(null), 0);
        assert_eq!(fff_grep_match_get_context_after_count(null), 0);
        assert!(!fff_grep_match_get_has_fuzzy_score(null));
        assert_eq!(fff_grep_match_get_fuzzy_score(null), 0);
        assert!(!fff_grep_match_get_is_binary(null));
        assert!(!fff_grep_match_get_is_definition(null));
        assert!(unsafe { fff_grep_match_get_context_before(null, 0) }.is_null());
        assert!(unsafe { fff_grep_match_get_context_after(null, 0) }.is_null());
        assert!(fff_grep_match_get_match_range(null, 0).is_null());
    }

    #[test]
    fn null_search_result_returns_zero() {
        let null = None;
        assert_eq!(fff_search_result_get_count(null), 0);
        assert_eq!(fff_search_result_get_total_matched(null), 0);
        assert_eq!(fff_search_result_get_total_files(null), 0);
    }

    #[test]
    fn null_grep_result_returns_zero_or_null() {
        let null = None;
        assert_eq!(fff_grep_result_get_count(null), 0);
        assert_eq!(fff_grep_result_get_total_matched(null), 0);
        assert_eq!(fff_grep_result_get_total_files_searched(null), 0);
        assert_eq!(fff_grep_result_get_total_files(null), 0);
        assert_eq!(fff_grep_result_get_filtered_file_count(null), 0);
        assert_eq!(fff_grep_result_get_next_file_offset(null), 0);
        assert!(fff_grep_result_get_regex_fallback_error(null).is_null());
    }

    #[test]
    fn null_result_returns_zero_or_null() {
        let null = None;
        assert!(!fff_result_get_success(null));
        assert!(fff_result_get_error(null).is_null());
        assert!(fff_result_get_handle(null).is_null());
        assert_eq!(fff_result_get_int_value(null), 0);
    }

    // ── data correctness tests ────────────────────────────────────────────────

    #[test]
    fn result_getters_return_correct_values() {
        let error = c"failed";
        let handle = ptr::dangling_mut();
        let result = FffResult {
            success: false,
            error: error.as_ptr().cast_mut(),
            handle,
            int_value: -7,
        };
        let p = Some(&result);
        assert!(!fff_result_get_success(p));
        assert_eq!(fff_result_get_error(p), error.as_ptr());
        assert_eq!(fff_result_get_handle(p), handle);
        assert_eq!(fff_result_get_int_value(p), -7);
    }

    #[test]
    fn file_item_getters_return_correct_values() {
        let (path, name) = (c"src/main.rs", c"main.rs");
        let item = make_file_item(path, name);
        let p = Some(&item);
        assert_eq!(fff_file_item_get_relative_path(p), path.as_ptr());
        assert_eq!(fff_file_item_get_file_name(p), name.as_ptr());
        assert!(fff_file_item_get_git_status(p).is_null());
        assert_eq!(fff_file_item_get_size(p), 1024);
        assert_eq!(fff_file_item_get_modified(p), 1_700_000_000);
        assert_eq!(fff_file_item_get_access_frecency_score(p), 10);
        assert_eq!(fff_file_item_get_modification_frecency_score(p), 20);
        assert_eq!(fff_file_item_get_total_frecency_score(p), 30);
        assert!(!fff_file_item_get_is_binary(p));
    }

    #[test]
    fn grep_match_getters_return_correct_values() {
        let (path, line) = (c"src/lib.rs", c"fn hello()");
        let m = make_grep_match(path, line);
        let p = Some(&m);
        assert_eq!(fff_grep_match_get_relative_path(p), path.as_ptr());
        assert_eq!(fff_grep_match_get_line_content(p), line.as_ptr());
        assert_eq!(fff_grep_match_get_line_number(p), 42);
        assert_eq!(fff_grep_match_get_byte_offset(p), 100);
        assert_eq!(fff_grep_match_get_col(p), 8);
        assert_eq!(fff_grep_match_get_size(p), 512);
        assert_eq!(fff_grep_match_get_modified(p), 1_600_000_000);
        assert_eq!(fff_grep_match_get_total_frecency_score(p), 5);
        assert_eq!(fff_grep_match_get_access_frecency_score(p), 6);
        assert_eq!(fff_grep_match_get_modification_frecency_score(p), 7);
        assert_eq!(fff_grep_match_get_match_ranges_count(p), 0);
        assert!(!fff_grep_match_get_has_fuzzy_score(p));
        assert!(!fff_grep_match_get_is_binary(p));
        assert!(fff_grep_match_get_is_definition(p));
    }

    #[test]
    fn score_components_and_nullable_inputs() {
        let score = FffScore {
            total: 123,
            base_score: 100,
            filename_bonus: 9,
            special_filename_bonus: 6,
            frecency_boost: 12,
            distance_penalty: -7,
            current_file_penalty: -5,
            combo_match_boost: 3,
            path_alignment_bonus: 5,
            exact_match: true,
            match_type: c"exact".as_ptr().cast_mut(),
        };
        let p = Some(&score);
        assert_eq!(fff_score_get_total(p), 123);
        assert_eq!(fff_score_get_base_score(p), 100);
        assert_eq!(fff_score_get_filename_bonus(p), 9);
        assert_eq!(fff_score_get_special_filename_bonus(p), 6);
        assert_eq!(fff_score_get_frecency_boost(p), 12);
        assert_eq!(fff_score_get_distance_penalty(p), -7);
        assert_eq!(fff_score_get_current_file_penalty(p), -5);
        assert_eq!(fff_score_get_combo_match_boost(p), 3);
        assert_eq!(fff_score_get_path_alignment_bonus(p), 5);
        assert!(fff_score_get_exact_match(p));
        assert_eq!(fff_score_get_match_type(p), score.match_type.cast_const());
        assert_eq!(fff_score_get_total(None), 0);
        assert!(!fff_score_get_exact_match(None));
        assert!(fff_score_get_match_type(None).is_null());
    }

    #[test]
    fn optional_file_and_match_fields() {
        let mut file = make_file_item(c"a", c"a");
        file.is_binary = true;
        file.git_status = c"modified".as_ptr().cast_mut();
        assert!(fff_file_item_get_is_binary(Some(&file)));
        assert_eq!(
            fff_file_item_get_git_status(Some(&file)),
            file.git_status.cast_const()
        );
        let mut hit = make_grep_match(c"a", c"line");
        hit.git_status = file.git_status;
        hit.has_fuzzy_score = true;
        hit.fuzzy_score = 255;
        hit.is_binary = true;
        let p = Some(&hit);
        assert_eq!(
            fff_grep_match_get_git_status(p),
            file.git_status.cast_const()
        );
        assert_eq!(fff_grep_match_get_file_name(p), hit.file_name.cast_const());
        assert!(fff_grep_match_get_is_binary(p));
        assert!(fff_grep_match_get_has_fuzzy_score(p));
        assert_eq!(fff_grep_match_get_fuzzy_score(p), 255);
    }

    #[test]
    fn search_result_getters_return_correct_values() {
        let r = make_search_result(5, 20, 100);
        let p = Some(&r);
        assert_eq!(fff_search_result_get_count(p), 5);
        assert_eq!(fff_search_result_get_total_matched(p), 20);
        assert_eq!(fff_search_result_get_total_files(p), 100);
    }

    #[test]
    fn grep_result_getters_return_correct_values() {
        let r = make_grep_result();
        let p = Some(&r);
        assert_eq!(fff_grep_result_get_count(p), 3);
        assert_eq!(fff_grep_result_get_total_matched(p), 10);
        assert_eq!(fff_grep_result_get_total_files_searched(p), 50);
        assert_eq!(fff_grep_result_get_total_files(p), 200);
        assert_eq!(fff_grep_result_get_filtered_file_count(p), 80);
        assert_eq!(fff_grep_result_get_next_file_offset(p), 51);
        assert!(fff_grep_result_get_regex_fallback_error(p).is_null());
    }

    #[test]
    fn owned_grep_context_and_ranges_survive_growth() {
        use crate::storage::Storage;
        let raw = Storage::build(|storage| {
            let mut m = make_grep_match(c"test.rs", c"");
            m.line_content = storage.string("embedded\0nul");
            m.context_before = storage.strings(&["before".into(), "☀".into()]);
            m.context_before_count = 2;
            m.context_after = storage.strings(&[]);
            m.match_ranges = storage.array((0..4096).map(|start| FffMatchRange {
                start,
                end: start + 1,
            }));
            m.match_ranges_count = 4096;
            m
        });
        unsafe {
            let m = raw.as_ref();
            assert_eq!(CStr::from_ptr(fff_grep_match_get_line_content(m)), c"");
            assert_eq!(
                CStr::from_ptr(fff_grep_match_get_context_before(m, 1)),
                c"☀"
            );
            assert!(fff_grep_match_get_context_before(m, 2).is_null());
            assert!(fff_grep_match_get_context_after(m, 0).is_null());
            assert_eq!((*fff_grep_match_get_match_range(m, 4095)).end, 4096);
            assert!(fff_grep_match_get_match_range(m, u32::MAX).is_null());
            drop(Box::from_raw(
                raw.cast::<crate::storage::Owned<FffGrepMatch>>(),
            ));
        }
    }
}
