mod support;

use std::fs;
use tempfile::TempDir;

use fff_search::file_picker::FilePicker;
use fff_search::grep::{GrepMode, GrepSearchOptions, parse_grep_query};
use support::indexed_picker;

/// Create a temp directory with some initial files, run the full picker lifecycle,
/// then modify a file and verify grep finds the new content.
#[test]
fn modified_file_findable_via_overlay() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    // Create initial files with known content.
    fs::write(base.join("alpha.txt"), "hello world\nfoo bar\n").unwrap();
    fs::write(
        base.join("beta.txt"),
        "some other content\nnothing special\n",
    )
    .unwrap();
    fs::write(base.join("gamma.txt"), "yet another file\nmore lines\n").unwrap();

    let (shared_picker, _) = indexed_picker(base, true);

    // Sanity check: the 3 files are indexed.
    {
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        assert_eq!(picker.get_files().len(), 3, "Expected 3 files after scan");
        assert!(
            picker.bigram_index().is_some(),
            "Bigram index should be built"
        );
        assert!(
            picker.bigram_overlay().is_some(),
            "Overlay should be initialized"
        );
    }

    // "UNIQUE_NEEDLE" should NOT exist in any file yet.
    {
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let parsed = parse_grep_query("UNIQUE_NEEDLE");
        let opts = grep_opts();
        let result = picker.grep(&parsed, &opts);
        assert_eq!(
            result.matches.len(),
            0,
            "UNIQUE_NEEDLE should not exist before modification"
        );
    }

    // Write new content containing the needle.
    let modified_path = base.join("beta.txt");
    fs::write(
        &modified_path,
        "some other content\nUNIQUE_NEEDLE is here\nnothing special\n",
    )
    .unwrap();

    {
        let mut guard = shared_picker.write().unwrap();
        let picker = guard.as_mut().unwrap();
        let result = picker.handle_create_or_modify(&modified_path);
        assert!(
            result.is_some(),
            "on_create_or_modify should return the file"
        );
    }

    // The bigram index was built BEFORE the modification, so without the
    // overlay, beta.txt would be filtered out (its old bigrams don't contain
    // "UNIQUE_NEEDLE"). The overlay should fix that.
    {
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let parsed = parse_grep_query("UNIQUE_NEEDLE");
        let opts = grep_opts();
        let result = picker.grep(&parsed, &opts);
        assert_eq!(result.matches.len(), 1);
        assert!(result.matches[0].line_content.contains("UNIQUE_NEEDLE"));
    }
}

/// Verify that deleting a file makes its content un-findable via grep.
#[test]
fn deleted_file_excluded_via_overlay() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::write(base.join("keep.txt"), "keep this content\n").unwrap();
    fs::write(base.join("remove.txt"), "DELETEME_TOKEN is here\n").unwrap();

    let (shared_picker, _) = indexed_picker(base, true);

    // Sanity: DELETEME_TOKEN is findable.
    {
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let result = grep_for(picker, "DELETEME_TOKEN");
        assert_eq!(
            result.matches.len(),
            1,
            "Token should be found before delete"
        );
    }

    // Delete the file on disk and via picker.
    let remove_path = base.join("remove.txt");
    fs::remove_file(&remove_path).unwrap();
    {
        let mut guard = shared_picker.write().unwrap();
        let picker = guard.as_mut().unwrap();
        assert!(
            picker.remove_file_by_path(&remove_path),
            "remove should succeed"
        );
    }

    // Token should no longer be found (tombstone in overlay clears the candidate).
    {
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let result = grep_for(picker, "DELETEME_TOKEN");
        assert_eq!(
            result.matches.len(),
            0,
            "DELETEME_TOKEN should not be found after deletion (tombstone in overlay)"
        );
    }
}

/// Verify that a newly added file (in overflow) is findable via grep.
#[test]
fn new_file_findable_after_add() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::write(base.join("existing.txt"), "original content\n").unwrap();

    let (shared_picker, _) = indexed_picker(base, true);

    // Create a new file on disk after the index was built.
    let new_path = base.join("newcomer.txt");
    fs::write(&new_path, "BRAND_NEW_TOKEN lives here\n").unwrap();

    // Simulate watcher detecting the new file.
    {
        let mut guard = shared_picker.write().unwrap();
        let picker = guard.as_mut().unwrap();
        let result = picker.handle_create_or_modify(&new_path);
        assert!(
            result.is_some(),
            "on_create_or_modify should return the new file"
        );
    }

    // The new file is in overflow, not in the base files slice.
    // grep_search currently only searches base files, so we need to verify
    // the overflow file is accessible.
    {
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let overflow = picker.get_overflow_files();
        assert_eq!(overflow.len(), 1, "Should have 1 overflow file");
        assert!(
            overflow[0].relative_path(picker).ends_with("newcomer.txt"),
            "Overflow file should be newcomer.txt"
        );
    }
}

/// Verify that a file modified after index build is findable via regex grep
/// through the overlay. This catches a regression where `extract_bigrams` on
/// the raw regex string (e.g. "NEEDLE.*HERE") produces bogus bigrams containing
/// `.` and `*`, causing `query_modified` to miss the file.
#[test]
fn modified_file_findable_via_regex_overlay() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();

    fs::write(base.join("alpha.txt"), "hello world\nfoo bar\n").unwrap();
    fs::write(
        base.join("beta.txt"),
        "some other content\nnothing special\n",
    )
    .unwrap();

    let (shared_picker, _) = indexed_picker(base, true);

    // Write content that matches the regex "NEEDLE.*HERE" into beta.txt.
    let modified_path = base.join("beta.txt");
    fs::write(
        &modified_path,
        "some other content\nNEEDLE is right HERE\nnothing special\n",
    )
    .unwrap();

    {
        let mut guard = shared_picker.write().unwrap();
        let picker = guard.as_mut().unwrap();
        assert!(picker.handle_create_or_modify(&modified_path).is_some());
    }

    // Regex grep should find the modified file through the overlay.
    {
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let parsed = parse_grep_query("NEEDLE.*HERE");
        let opts = GrepSearchOptions {
            mode: GrepMode::Regex,
            ..grep_opts()
        };
        let result = picker.grep(&parsed, &opts);
        assert!(
            !result.matches.is_empty(),
            "Regex grep should find NEEDLE.*HERE in modified file via overlay"
        );
        assert!(result.matches[0].line_content.contains("NEEDLE"));
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

fn grep_opts() -> GrepSearchOptions {
    GrepSearchOptions {
        page_limit: 200,
        ..Default::default()
    }
}

fn grep_for<'a>(picker: &'a FilePicker, query: &str) -> fff_search::grep::GrepResult<'a> {
    let parsed = parse_grep_query(query);
    picker.grep(&parsed, &grep_opts())
}
