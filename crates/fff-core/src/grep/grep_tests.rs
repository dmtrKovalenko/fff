use super::grep::replace_newline_escapes;
use super::*;

use crate::file_picker::{FilePicker, FilePickerOptions};
use crate::index::BigramIndexBuilder;
use std::io::Write;
use std::sync::atomic::AtomicBool;

#[test]
fn large_literal_search_keeps_window_boundary_and_eof_matches() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large.txt");
    let mut data = vec![b'a'; 2 * 1024 * 1024 + 129];
    for chunk in data.as_chunks_mut::<64>().0 {
        chunk[63] = b'\n';
    }
    let needle = b"NeedleHere";
    let end = data.len() - needle.len();
    let start = 96 * 1024 - 3;
    data[start..start + needle.len()].copy_from_slice(needle);
    data[end..].copy_from_slice(needle);
    std::fs::write(&path, &data).unwrap();
    let picker = unindexed_picker(&root);

    let mut options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        casing: Some(Casing::Insensitive),
        max_file_size: data.len() as u64 - 1,
        ..Default::default()
    };
    let query = parse_grep_query("needlehere");
    assert!(picker.grep(&query, &options).matches.is_empty());
    options.max_file_size += 1;
    let other = parse_grep_query("added");
    assert!(picker.grep(&other, &options).matches.is_empty());
    #[cfg(unix)]
    assert_eq!(cached(&picker), (1, 0));
    let result = picker.grep(&query, &options);
    let offsets: Vec<_> = result
        .matches
        .iter()
        .map(|hit| hit.byte_offset as usize + hit.col)
        .collect();
    assert_eq!(offsets, [start, end]);
    for (hit, offset) in result.matches.iter().zip([start, end]) {
        let lines = memchr::memchr_iter(b'\n', &data[..offset]).count();
        assert_eq!(hit.line_number, 1 + lines as u64);
    }
    #[cfg(unix)]
    {
        let needed = data
            .split_inclusive(|&b| b == b'\n')
            .filter(|line| line.windows(needle.len()).any(|slice| slice == needle))
            .map(|line| line.len() as u64)
            .sum::<u64>();
        assert_eq!(cached(&picker), (1, needed));
    }
    options.max_matches_per_file = 1;
    options.before_context = 1;
    let repeated = picker.grep(&query, &options);
    assert_eq!(repeated.matches.len(), 1);
    assert_eq!(repeated.matches[0].context_before, ["a".repeat(63)]);
    #[cfg(unix)]
    {
        assert_eq!(cached(&picker), (1, 4 * 64));
        options.max_matches_per_file = 0;
        assert_eq!(picker.grep(&query, &options).matches.len(), 2);
        assert_eq!(cached(&picker), (1, 4 * 64 + 129));
        options.max_matches_per_file = 1;
    }

    let cold = unindexed_picker(&root);
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"\nadded")
        .unwrap();
    for picker in [&picker, &cold] {
        assert!(picker.grep(&other, &options).matches.is_empty());
    }
    options.max_file_size += 6;
    for picker in [&picker, &cold] {
        assert_eq!(picker.grep(&other, &options).matches.len(), 1);
    }
}

#[cfg(unix)]
#[test]
fn rescan_keeps_runtime_cache_limits_and_resets_usage() {
    use crate::types::ContentCacheBudget;

    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("test.txt"), "needle").unwrap();
    let mut picker = unindexed_picker(&root);
    assert!(!picker.has_explicit_cache_budget());
    let find = |picker: &FilePicker| {
        let result = picker.grep(&parse_grep_query("needle"), &GrepSearchOptions::default());
        assert_eq!(result.matches.len(), 1);
        assert_eq!(cached(picker), (1, 6));
    };
    find(&picker);
    picker.set_cache_budget(ContentCacheBudget::from_overrides(1, 6, 6).unwrap());
    assert_eq!(cached(&picker), (0, 0));
    find(&picker);
    let snapshot = picker.export_layer(0).unwrap();
    picker.collect_files().unwrap();
    let check = |picker: &FilePicker| {
        let b = picker.cache_budget();
        assert_eq!((b.max_files, b.max_bytes, b.max_file_size), (1, 6, 6));
        assert!(picker.has_explicit_cache_budget());
        assert_eq!(cached(picker), (0, 0));
    };
    check(&picker);
    find(&picker);
    picker.import_base(snapshot, None).unwrap();
    check(&picker);
}

#[cfg(unix)]
#[test]
fn cached_lines_respect_casing_and_invalidate_on_replacement() {
    for rows in [300, 6_000, 10_000] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("case.txt");
        let data = format!("{}NEEDLE\n", "filler\n".repeat(rows));
        std::fs::write(&path, &data).unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: dir.path().to_string_lossy().into_owned(),
            enable_content_indexing: false,
            cache_budget: Some(crate::types::ContentCacheBudget::with_max_files(1)),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let find = |pattern: &str, casing| {
            let options = GrepSearchOptions {
                mode: GrepMode::PlainText,
                casing: Some(casing),
                ..Default::default()
            };
            picker
                .grep(&parse_grep_query(pattern), &options)
                .matches
                .len()
        };
        use Casing::{Insensitive, Sensitive};
        assert_eq!(find("needle", Sensitive), 0);
        assert_eq!(find("needles", Sensitive), 0);
        assert_eq!(cached(&picker), (1, 0));

        assert_eq!(find("needle", Insensitive), 1);
        assert_eq!(find("needle", Sensitive), 0);
        assert_eq!(cached(&picker), (1, 7));
        let replacement = dir.path().join("other");
        std::fs::write(&replacement, data.replace("NEEDLE", "needle")).unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        std::fs::File::open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(find("needle", Sensitive), 1);
        assert_eq!(find("NEEDLE", Sensitive), 0);
    }
}

#[cfg(unix)]
#[test]
fn smart_case_reuses_candidates_and_checks_the_original_spelling() {
    let root = tempfile::tempdir().unwrap();
    let content = format!("{}needle\nNEEDLE\nNeedle\n", "pad\n".repeat(600));
    std::fs::write(root.path().join("mixed.txt"), content).unwrap();
    let picker = unindexed_picker(&root);
    for word in ["NoSuchWord", "nosuchword", "NOSUCHWORD"] {
        let result = picker.grep(&parse_grep_query(word), &GrepSearchOptions::default());
        assert!(result.matches.is_empty());
        assert_eq!(cached(&picker), (1, 0));
    }
    let picker = unindexed_picker(&root);
    for (word, limit, expected) in [
        ("Needle", 0, &[603][..]),
        ("needle", 2, &[601, 602]),
        ("NEEDLE", 1, &[602]),
        ("NeeDle", 1, &[]),
    ] {
        let options = GrepSearchOptions {
            max_matches_per_file: limit,
            ..Default::default()
        };
        let result = picker.grep(&parse_grep_query(word), &options);
        let lines: Vec<_> = result.matches.iter().map(|hit| hit.line_number).collect();
        assert_eq!(lines, expected, "{word}");
        assert_eq!(cached(&picker), (1, 21));
    }

    let options = GrepSearchOptions {
        smart_case: false,
        ..Default::default()
    };
    let result = picker.grep(&parse_grep_query("needle"), &options);
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].line_number, 601);
}

#[cfg(unix)]
#[test]
fn oversized_matching_lines_can_reuse_the_full_read() {
    use crate::types::{ContentCacheBudget, Stamp};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("large.txt");
    let text = format!("{}needle_here", "x".repeat(300 * 1024));
    std::fs::write(&path, &text).unwrap();
    std::fs::write(root.path().join("small.txt"), "small").unwrap();
    let size = text.len() as u64;
    let stamp = Stamp::for_file(&std::fs::File::open(path).unwrap(), size).unwrap();
    let mut bits = vec![0; 16 * 1024];
    CachedLines::record_blocks(&mut bits, text.as_bytes(), 0);
    let query = parse_grep_query("needle_here");

    for (summary, cap, retained) in [
        (false, 256 * 1024, (1, 5)),
        (false, 512 * 1024, (2, size + 5)),
        (true, 256 * 1024, (2, bits.len() as u64 + 5)),
        (true, 512 * 1024, (2, size + 5)),
    ] {
        let mut picker = unindexed_picker(&root);
        picker.set_cache_budget(ContentCacheBudget::from_overrides(2, cap, 0).unwrap());
        if summary {
            let file = picker
                .get_files()
                .iter()
                .find(|item| item.size == size)
                .unwrap();
            let blocks = CachedLines::Blocks(bits.clone().into());
            file.cache_lines(picker.cache_budget(), stamp, blocks);
            assert_eq!(cached(&picker), (1, bits.len() as u64));
        }

        for _ in 0..2 {
            let result = picker.grep(&query, &GrepSearchOptions::default());
            assert_eq!(result.matches.len(), 1);
            assert_eq!(cached(&picker), retained);
        }
    }
}

#[cfg(unix)]
#[test]
fn a_changed_query_can_use_spare_cache_space_after_a_miss() {
    let root = tempfile::tempdir().unwrap();
    for (i, kib) in [2, 2, 2, 2, 2, 12, 24, 40].into_iter().enumerate() {
        std::fs::write(root.path().join(format!("{i}.txt")), vec![b'a'; kib * 1024]).unwrap();
    }
    let mut picker = unindexed_picker(&root);
    picker.set_cache_budget(
        crate::types::ContentCacheBudget::from_overrides(8, 64 * 1024, 0).unwrap(),
    );
    let options = GrepSearchOptions::default();
    for (word, kib) in [
        ("Missing", 0),
        ("MissingMore", 0),
        ("Miss", 0),
        ("Other", 46),
    ] {
        assert!(
            picker
                .grep(&parse_grep_query(word), &options)
                .matches
                .is_empty()
        );
        assert_eq!(cached(&picker), (8, kib * 1024));
    }
}

#[cfg(unix)]
#[test]
fn keep_context_lines_until_an_unrelated_hit() {
    let root = tempfile::tempdir().unwrap();
    let open = |text: &str| {
        std::fs::write(root.path().join("context.txt"), text).unwrap();
        let mut picker = unindexed_picker(&root);
        picker.set_cache_budget(
            crate::types::ContentCacheBudget::from_overrides(1, 64 * 1024, 0).unwrap(),
        );
        picker
    };
    let mut text = "a\nfirst\nb\nsecond\nc\n".to_owned();
    text.push_str(&"x".repeat(16 * 1024 - text.len()));
    let picker = open(&text);
    let options = GrepSearchOptions {
        before_context: 1,
        after_context: 1,
        ..Default::default()
    };
    let first = parse_grep_query("first");
    assert_eq!(picker.grep(&first, &options).matches[0].line_number, 2);
    assert_eq!(cached(&picker), (1, text.len() as u64));

    text.push('x');
    let picker = open(&text);
    assert_eq!(picker.grep(&first, &options).matches[0].line_number, 2);
    let lines = (1, b"a\nfirst\nb\n".len() as u64);
    assert_eq!(cached(&picker), lines);
    for term in ["MissingTerm", "miss", "isMISSINGNow"] {
        assert!(
            picker
                .grep(&parse_grep_query(term), &options)
                .matches
                .is_empty()
        );
        assert_eq!(cached(&picker), lines);
    }
    assert_eq!(
        picker.grep(&first, &options).matches[0].context_after,
        ["b"]
    );
    assert_eq!(cached(&picker), lines);

    let next = picker.grep(&parse_grep_query("second"), &options);
    assert_eq!(next.matches[0].context_before, ["b"]);
    assert_eq!(next.matches[0].context_after, ["c"]);
    assert_eq!(cached(&picker), (1, text.len() as u64));
    assert_eq!(picker.grep(&first, &options).matches[0].line_number, 2);
}

#[cfg(unix)]
#[test]
fn broadening_a_search_can_replace_context_at_the_cache_boundary() {
    let root = tempfile::tempdir().unwrap();
    let size = crate::constants::FRESH_MMAP_THRESHOLD;
    let mut data = vec![b'x'; size as usize];
    for line in data.as_chunks_mut::<4096>().0 {
        line[..6].copy_from_slice(b"search");
        line[4095] = b'\n';
    }
    data[6..10].copy_from_slice(b"_one");
    std::fs::write(root.path().join("context.txt"), data).unwrap();
    let mut picker = unindexed_picker(&root);
    picker.set_cache_budget(crate::types::ContentCacheBudget::from_overrides(1, size, 0).unwrap());
    let options = GrepSearchOptions {
        after_context: 1,
        max_matches_per_file: 0,
        ..Default::default()
    };
    let first = picker.grep(&parse_grep_query("search_one"), &options);
    assert_eq!(first.matches.len(), 1);
    assert_eq!(cached(&picker), (1, 8192));
    let all = picker.grep(&parse_grep_query("search"), &options);
    assert_eq!(all.matches.len() as u64, size / 4096);
    assert_eq!(cached(&picker), (1, size));
}

#[cfg(unix)]
#[test]
fn large_context_survives_a_miss_and_moves_to_the_next_hit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("context.txt");
    let mut data = String::from("a\nfirst\nb\nFilePickerOther\nc\n");
    data.push_str(&"pad\n".repeat(512 * 1024));
    let size = data.len() as u64;
    for budget in [64 * 1024, size - 1, size, size + 1] {
        std::fs::write(&path, &data).unwrap();
        let mut picker = unindexed_picker(&root);
        picker.set_cache_budget(
            crate::types::ContentCacheBudget::from_overrides(1, budget, 0).unwrap(),
        );
        let find = |word, casing| {
            let options = GrepSearchOptions {
                casing: Some(casing),
                before_context: 1,
                after_context: 1,
                ..Default::default()
            };
            picker.grep(&parse_grep_query(word), &options).matches
        };

        let first = find("first", Casing::Insensitive);
        assert_eq!(first[0].line_number, 2);
        let initial = (1, b"a\nfirst\nb\n".len() as u64);
        assert_eq!(cached(&picker), initial);
        for miss in ["FilePickerOpt", "FILEPICKEROPTIONS"] {
            assert!(find(miss, Casing::Insensitive).is_empty());
            assert_eq!(cached(&picker), initial);
        }
        assert_eq!(find("first", Casing::Insensitive)[0].context_after, ["b"]);
        let other = find("FilePickerOther", Casing::Insensitive);
        assert_eq!(other[0].line_number, 4);
        assert_eq!(
            cached(&picker),
            (1, b"b\nFilePickerOther\nc\n".len() as u64)
        );

        assert!(find("FIRST", Casing::Sensitive).is_empty());
        assert_eq!(find("FIRST", Casing::Insensitive)[0].line_number, 2);
        assert!(find("missing", Casing::Insensitive).is_empty());
        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, data.replacen("pad\npad", "missing", 1)).unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert_eq!(find("missing", Casing::Insensitive)[0].line_number, 6);
    }
}

#[cfg(unix)]
#[test]
fn cached_context_miss_does_not_hide_a_same_size_replacement() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("example.txt");
    let text = format!("start\nend\n{}", "pad\n".repeat(5000));
    std::fs::write(&path, &text).unwrap();
    let picker = unindexed_picker(&root);
    let options = GrepSearchOptions {
        after_context: 1,
        ..Default::default()
    };
    let find = |term| picker.grep(&parse_grep_query(term), &options).matches;
    assert_eq!(find("start").len(), 1);
    assert!(find("later").is_empty());
    assert_eq!(cached(&picker), (1, b"start\nend\n".len() as u64));

    let new = root.path().join("replacement.txt");
    std::fs::write(&new, text.replace("start", "LATER")).unwrap();
    let modified = path.metadata().unwrap().modified().unwrap();
    std::fs::File::open(&new)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    std::fs::rename(new, path).unwrap();
    assert_eq!(find("late")[0].context_after, ["end"]);
}

#[cfg(unix)]
#[test]
fn matching_every_line_keeps_one_copy_for_unrelated_queries() {
    let root = tempfile::tempdir().unwrap();
    let data = "Controller\n".repeat(512);
    std::fs::write(root.path().join("dense.txt"), &data).unwrap();
    let picker = unindexed_picker(&root);
    let options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        max_matches_per_file: 512,
        page_limit: usize::MAX,
        ..Default::default()
    };
    for (query, count) in [("Controller", 512), ("Absent", 0), ("troller", 512)] {
        let result = picker.grep(&parse_grep_query(query), &options);
        assert_eq!(result.matches.len(), count);
        assert_eq!(cached(&picker), (1, data.len() as u64));
    }
}

#[cfg(unix)]
#[test]
fn concurrent_literal_searches_charge_only_the_surviving_entry() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("shared.txt");
    let rows = crate::constants::FRESH_MMAP_THRESHOLD as usize / 4;
    let data = format!("{}Alpha\nBeta\nBetaTail\n", "pad\n".repeat(rows));
    std::fs::write(&path, data).unwrap();
    let mut picker = unindexed_picker(&root);
    let check = |word: &str, expected| {
        let options = GrepSearchOptions {
            mode: GrepMode::PlainText,
            max_matches_per_file: 0,
            ..Default::default()
        };
        let result = picker.grep(&parse_grep_query(word), &options);
        assert_eq!(result.matches.len(), expected);
        for hit in result.matches {
            assert!(hit.line_content.starts_with(word));
        }
    };
    check("Missing", 0);
    std::thread::scope(|scope| {
        for (word, hits) in [("Beta", 2), ("BetaTail", 1), ("Alpha", 1), ("Missing", 0)] {
            scope.spawn(move || {
                for _ in 0..16 {
                    check(word, hits);
                }
            });
        }
    });
    check("Alpha", 1);
    assert_eq!(cached(&picker), (1, 6));
    picker.handle_create_or_modify(&path).unwrap();
    assert_eq!(cached(&picker), (0, 0));
}

#[cfg(unix)]
#[test]
fn partial_literal_results_must_cover_the_current_query_and_limit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("matches.txt");
    let row = format!("{:<127}\n", "RegularHit");
    let rows = 1996;
    let data = format!(
        "{}{:<127}\nLastRecord\n",
        row.repeat(rows - 1),
        "RegularHitTail"
    );
    let query = parse_grep_query("RegularHit");
    for cap in [3, 200] {
        std::fs::write(&path, &data).unwrap();
        let mut picker = unindexed_picker(&root);
        let mut options = GrepSearchOptions {
            mode: GrepMode::PlainText,
            max_matches_per_file: cap,
            page_limit: usize::MAX,
            ..Default::default()
        };
        for _ in 0..2 {
            let result = picker.grep(&query, &options);
            assert_eq!(result.matches.len(), cap);
            let last = &result.matches[cap - 1];
            assert_eq!(last.line_number, cap as u64);
            assert_eq!(last.byte_offset, ((cap - 1) * row.len()) as u64);
        }
        assert_eq!(cached(&picker), (1, (cap * row.len()) as u64));
        for (limit, expected) in [(cap + 600, cap + 600), (0, rows)] {
            options.max_matches_per_file = limit;
            assert_eq!(picker.grep(&query, &options).matches.len(), expected);
            assert_eq!(cached(&picker), (1, (expected * row.len()) as u64));
        }
        let tail = picker.grep(&parse_grep_query("LastRecord"), &options);
        assert_eq!(tail.matches[0].byte_offset, (rows * row.len()) as u64);
        assert_eq!(cached(&picker), (1, 11));

        options.max_matches_per_file = cap;
        assert_eq!(picker.grep(&query, &options).matches.len(), cap);
        let narrow = picker.grep(&parse_grep_query("RegularHitTail"), &options);
        assert_eq!(narrow.matches.len(), 1);
        assert_eq!(narrow.matches[0].line_number, rows as u64);
        assert_eq!(
            narrow.matches[0].byte_offset,
            ((rows - 1) * row.len()) as u64
        );
        assert_eq!(picker.grep(&query, &options).matches.len(), cap);
        std::fs::write(&path, data.replace("RegularHit", "NoMoreHits")).unwrap();
        assert!(picker.grep(&query, &options).matches.is_empty());
        picker.handle_create_or_modify(&path).unwrap();
        assert_eq!(cached(&picker), (0, 0));
    }

    // The last candidate fits as context. Its own following line does not.
    std::fs::write(&path, &data).unwrap();
    let mut picker = unindexed_picker(&root);
    let budget = (rows * row.len()) as u64;
    picker
        .set_cache_budget(crate::types::ContentCacheBudget::from_overrides(1, budget, 0).unwrap());
    let mut options = GrepSearchOptions {
        max_matches_per_file: rows - 1,
        page_limit: usize::MAX,
        after_context: 1,
        ..Default::default()
    };
    assert_eq!(picker.grep(&query, &options).matches.len(), rows - 1);
    assert_eq!(cached(&picker), (1, budget));
    options.max_matches_per_file = 1;
    let hits = picker
        .grep(&parse_grep_query("RegularHitTail"), &options)
        .matches;
    assert_eq!(hits[0].context_after, ["LastRecord"]);

    options.mode = GrepMode::Regex;
    options.after_context = 0;
    // The hit fits in the last scan, even though all the candidates would not.
    std::fs::write(&path, format!("{data}{}", row.repeat(100))).unwrap();
    let mut picker = unindexed_picker(&root);
    let budget = (2048 * row.len()) as u64;
    picker
        .set_cache_budget(crate::types::ContentCacheBudget::from_overrides(1, budget, 0).unwrap());
    for (word, expected) in [
        ("RegularHit.*Tail", 1),
        ("RegularHit.*[TZ][ab][ij][lm]", 2048),
    ] {
        let hits = picker.grep(&parse_grep_query(word), &options).matches;
        assert_eq!(hits[0].line_number, rows as u64);
        assert_eq!(cached(&picker), (1, (row.len() * expected) as u64));
    }
    let hits = picker
        .grep(&parse_grep_query("RegularHit.+"), &options)
        .matches;
    assert_eq!(hits[0].line_number, 1);
}

#[cfg(unix)]
#[test]
fn cached_lines_keep_their_positions_as_a_literal_grows() {
    let root = tempfile::tempdir().unwrap();
    let line = "No match here\r\n";
    let gap = line.repeat(7000);
    let mut data = String::new();
    let mut offsets = Vec::new();
    for name in ["Pear", "Pearl", "Peach", "Peanut", "Pearl"] {
        data.push_str(&gap);
        offsets.push(data.len() as u64);
        data.push_str(name);
        data.push_str("\r\n");
    }
    std::fs::write(root.path().join("fruit.txt"), data).unwrap();
    let mut picker = unindexed_picker(&root);
    let mut options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        max_matches_per_file: 0,
        ..Default::default()
    };
    for (pattern, limit, positions) in [
        ("Pea", 0, &[0, 1, 2, 3, 4][..]),
        ("Pear", 2, &[0, 1]),
        ("Pearl", 0, &[1, 4]),
        ("Peanuts", 0, &[]),
        ("Pea", 0, &[0, 1, 2, 3, 4]),
    ] {
        options.max_matches_per_file = limit;
        let result = picker.grep(&parse_grep_query(pattern), &options);
        assert_eq!(result.matches.len(), positions.len());
        for (hit, &i) in result.matches.iter().zip(positions) {
            assert_eq!(hit.byte_offset, offsets[i]);
            assert_eq!(hit.line_number, (i as u64 + 1) * 7001);
        }
        assert_eq!(cached(&picker), (1, 35));
    }
    assert!(picker.remove_file_by_path(root.path().join("fruit.txt")));
    assert_eq!(cached(&picker), (0, 0));
}

#[cfg(unix)]
#[test]
fn cached_lines_cover_a_more_specific_term_anywhere_in_the_word() {
    let root = tempfile::tempdir().unwrap();
    let hits = "FooBar\nFOOBAR\nbar!\n";
    let data = format!("{}{hits}", "padding\n".repeat(500));
    std::fs::write(root.path().join("words.txt"), data).unwrap();
    let picker = unindexed_picker(&root);
    for (word, expected) in [
        ("bar", 3),
        ("FooBar", 1),
        ("foobar", 2),
        ("oBar", 1),
        ("bar!", 1),
    ] {
        let result = picker.grep(&parse_grep_query(word), &GrepSearchOptions::default());
        assert_eq!(result.matches.len(), expected, "{word}");
        assert_eq!(cached(&picker), (1, hits.len() as u64));
    }
}

#[cfg(unix)]
#[test]
fn regex_prefilter_preserves_file_anchors_and_alternatives() {
    let root = tempfile::tempdir().unwrap();
    let mut data = format!("{}Controller1\nController2\ntail\n", "pad\n".repeat(700));
    data.push_str(&"x".repeat(8 * 1024 - data.len()));
    let path = root.path().join("words.txt");
    std::fs::write(&path, &data).unwrap();
    let options = GrepSearchOptions {
        mode: GrepMode::Regex,
        max_matches_per_file: 0,
        ..Default::default()
    };
    let count = |picker: &FilePicker, pattern: &str| {
        picker
            .grep(&parse_grep_query(pattern), &options)
            .matches
            .len()
    };

    let picker = unindexed_picker(&root);
    assert_eq!(count(&picker, "Controller[12]"), 2);
    assert_eq!(cached(&picker), (1, data.len() as u64));

    std::fs::write(&path, data + "x").unwrap();
    let picker = unindexed_picker(&root);
    assert_eq!(count(&picker, "Controller[12]"), 2);
    assert_eq!(cached(&picker), (1, 24));
    assert_eq!(count(&picker, r"\AController[12]"), 0);
    assert_eq!(count(&picker, r"Controller[12]\n\z"), 0);
    assert_eq!(count(&picker, r"^Controller[12]$"), 2);

    let picker = unindexed_picker(&root);
    assert_eq!(count(&picker, r"\AAbsent[0-9]+"), 0);
    assert_eq!(cached(&picker), (1, 4));
    assert_eq!(count(&picker, r"(?-m)^Controller.*"), 0);
    assert_eq!(cached(&picker), (1, 4));
    assert_eq!(count(&picker, r"\Apad.*"), 700);

    let picker = unindexed_picker(&root);
    assert_eq!(count(&picker, r"Other\s+Word"), 0);
    assert_eq!(cached(&picker), (1, 0));
    assert_eq!(count(&picker, "Other[0-9]+"), 0);
    assert_eq!(cached(&picker), (1, 0));
    assert_eq!(count(&picker, "Absent|Controller[12]"), 2);
    assert_eq!(count(&picker, "(?i)conTrolLer[12]"), 2);

    // Regex queries skip rare pairs. Keep Controller in two of three files.
    let size = std::fs::copy(&path, root.path().join("copy.txt")).unwrap();
    std::fs::write(root.path().join("other.txt"), "unrelated").unwrap();
    let mut picker = unindexed_picker(&root);
    index_fixture(&mut picker);
    assert_eq!(count(&picker, r"\AController[12]"), 0);
    assert_eq!(cached(&picker), (2, 8));
    assert_eq!(count(&picker, r"Controller(?:Z)?$"), 0);
    assert_eq!(cached(&picker), (2, 2 * size));
    assert_eq!(count(&picker, r"^Controller[12]$"), 4);
}

#[cfg(unix)]
#[test]
fn file_anchor_misses_require_a_complete_current_first_line() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("words.txt");
    let data = format!("none\r\nword\n{}\n", "z".repeat(2048));
    std::fs::write(&path, &data).unwrap();
    let options = GrepSearchOptions {
        mode: GrepMode::Regex,
        after_context: 1,
        max_matches_per_file: 1,
        ..Default::default()
    };
    let picker = unindexed_picker(&root);
    let query = parse_grep_query(r"\Aword.*");
    assert!(picker.grep(&query, &options).matches.is_empty());
    assert_eq!(cached(&picker), (1, 6));

    let new = root.path().join("replacement.txt");
    std::fs::write(&new, data.replacen("none", "word", 1)).unwrap();
    std::fs::rename(&new, &path).unwrap();
    let hits = picker.grep(&query, &options).matches;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].context_after, ["word"]);

    let query = parse_grep_query(r"\A.*word");
    for suffix in ["", "\nend"] {
        std::fs::write(&path, format!("{}word{suffix}", "z".repeat(2048))).unwrap();
        let picker = unindexed_picker(&root);
        assert_eq!(picker.grep(&query, &options).matches.len(), 1);
    }

    let mut first = "z".repeat(8191);
    let tail = "z".repeat(1024 * 1024);
    std::fs::write(&path, format!("{first}\nword\n{tail}")).unwrap();
    let picker = unindexed_picker(&root);
    assert!(picker.grep(&query, &options).matches.is_empty());
    assert_eq!(cached(&picker), (1, 8192));

    first.push('z');
    std::fs::write(&path, format!("{first}word\n{tail}")).unwrap();
    let picker = unindexed_picker(&root);
    assert_eq!(picker.grep(&query, &options).matches.len(), 1);
}

#[cfg(unix)]
#[test]
fn regex_classes_cannot_match_across_omitted_lines() {
    let root = tempfile::tempdir().unwrap();
    let mut data = "padding\n".repeat(1200);
    data.push_str("import\nskip\n{open}\nimport\t{\r\nimport\n{\nimport {");
    std::fs::write(root.path().join("code.txt"), data).unwrap();
    let picker = unindexed_picker(&root);
    let options = GrepSearchOptions {
        mode: GrepMode::Regex,
        max_matches_per_file: 0,
        ..Default::default()
    };
    for pattern in [r"import\s+\{", r"import[^a-z]+\{", r"import(?s:.+)\{"] {
        let query = parse_grep_query(pattern);
        let result = picker.grep(&query, &options);
        let lines: Vec<_> = result.matches.iter().map(|m| m.line_number).collect();
        assert_eq!(lines, [1204, 1207], "{pattern}");
        assert_eq!(cached(&picker), (1, 7 + 10 + 7 + 8));
    }
}

#[cfg(unix)]
#[test]
fn regex_boundaries_still_apply_to_cached_literal_lines() {
    let root = tempfile::tempdir().unwrap();
    let data = format!(
        "{}FooBar\r\n#Foo\nFoo\r\nFoo\nFoo",
        "padding\n".repeat(10_000)
    );
    std::fs::write(root.path().join("words.txt"), data).unwrap();
    let picker = unindexed_picker(&root);
    let mut options = GrepSearchOptions {
        mode: GrepMode::Regex,
        max_matches_per_file: 1,
        ..Default::default()
    };
    for (pattern, cap, lines) in [
        ("Foo", 1, &[1][..]),
        (r"\bFoo\b", 1, &[2]),
        (r"^Foo$", 0, &[4, 5]),
        (r"^Foo", 0, &[1, 3, 4, 5]),
        (r"Foo$", 0, &[2, 4, 5]),
        (r"\bfoo\b", 0, &[2, 3, 4, 5]),
        (r"\BFoo", 0, &[]),
        (r"Foo\B", 0, &[1]),
        (r"^Foo(Bar)?\r?$", 0, &[1, 3, 4, 5]),
    ] {
        options.max_matches_per_file = cap;
        let result = picker.grep(&parse_grep_query(pattern), &options);
        let actual: Vec<_> = result
            .matches
            .iter()
            .map(|hit| hit.line_number - 10_000)
            .collect();
        assert_eq!(actual, lines, "{pattern}");
    }
}

#[test]
fn sparse_literal_hits_keep_absolute_offsets_and_context_as_the_query_grows() {
    let root = tempfile::tempdir().unwrap();
    let prefix = "before\r\n".repeat(40_000);
    let line = "雪 UniqueByte and UniqueBytes aAaAa";
    std::fs::write(
        root.path().join("sparse.txt"),
        format!("{prefix}{line}\r\nafter\n"),
    )
    .unwrap();
    let picker = unindexed_picker(&root);
    let mut options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        casing: Some(Casing::Sensitive),
        ..Default::default()
    };
    for needle in ["Unique", "UniqueByte", "UniqueBytes"] {
        let result = picker.grep(&parse_grep_query(needle), &options);
        assert_eq!(result.matches.len(), 1);
        let hit = &result.matches[0];
        assert_eq!(hit.byte_offset, prefix.len() as u64);
        assert_eq!(hit.line_number, 40_001);
        assert_eq!(hit.line_content, line);
        assert_eq!(hit.col, line.find(needle).unwrap());
        assert_eq!(hit.match_byte_offsets.len(), line.matches(needle).count());
    }
    assert!(
        picker
            .grep(&parse_grep_query("UniqueBytesZ"), &options)
            .matches
            .is_empty()
    );
    let regex = GrepSearchOptions {
        mode: GrepMode::Regex,
        casing: Some(Casing::Insensitive),
        ..Default::default()
    };
    let result = picker.grep(&parse_grep_query("aaa"), &regex);
    let col = line.find("aAaAa").unwrap() as u32;
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].line_number, 40_001);
    assert_eq!(result.matches[0].byte_offset, prefix.len() as u64);
    assert_eq!(
        result.matches[0].match_byte_offsets.as_slice(),
        &[(col, col + 3)]
    );
    #[cfg(unix)]
    assert_eq!(cached(&picker), (1, (line.len() + 2) as u64));

    let wildcard = picker.grep(&parse_grep_query("Uniq.eBytes"), &regex);
    assert_eq!(wildcard.matches.len(), 1);

    options.before_context = 1;
    options.after_context = 1;
    let result = picker.grep(&parse_grep_query("UniqueByte"), &options);
    assert_eq!(result.matches[0].context_before, ["before"]);
    assert_eq!(result.matches[0].context_after, ["after"]);
    #[cfg(unix)]
    assert_eq!(cached(&picker), (1, (8 + line.len() + 2 + 6) as u64));
    options.before_context = 2;
    let result = picker.grep(&parse_grep_query("UniqueBytes"), &options);
    assert_eq!(result.matches[0].context_before, ["before", "before"]);
    assert_eq!(result.matches[0].context_after, ["after"]);
    assert_eq!(result.matches[0].byte_offset, prefix.len() as u64);
}

#[test]
fn context_limits_can_exceed_the_available_text() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("short.txt"), "left\r\ncenter\nright").unwrap();
    let picker = unindexed_picker(&root);
    let options = GrepSearchOptions {
        before_context: usize::MAX,
        after_context: usize::MAX,
        ..Default::default()
    };
    let hits = picker.grep(&parse_grep_query("center"), &options).matches;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].context_before, ["left"]);
    assert_eq!(hits[0].context_after, ["right"]);
}

#[test]
fn context_across_read_windows_uses_the_original_neighbours() {
    let root = tempfile::tempdir().unwrap();
    let data = format!(
        "{}near1\nnear2\nnext\n",
        "a\n".repeat((1024 * 1024 - 6) / 2)
    );
    std::fs::write(root.path().join("near.txt"), data).unwrap();
    let options = GrepSearchOptions {
        before_context: 1,
        after_context: 1,
        max_matches_per_file: 0,
        ..Default::default()
    };
    let picker = unindexed_picker(&root);
    for _ in 0..2 {
        let hits = picker.grep(&parse_grep_query("near"), &options).matches;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].context_before, ["a"]);
        assert_eq!(hits[0].context_after, ["near2"]);
        assert_eq!(hits[1].context_before, ["near1"]);
        assert_eq!(hits[1].context_after, ["next"]);
    }
}

#[test]
fn large_tail_files_keep_rank_and_allow_resuming_after_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let mut data = vec![b'x'; crate::constants::MAX_INDEXABLE_FILE_SIZE + 1];
    data[..7].copy_from_slice(b"needle\n");
    std::fs::write(root.path().join("small.txt"), b"needle\n").unwrap();
    std::fs::write(root.path().join("medium.txt"), b"needle!\n").unwrap();
    let path = root.path().join("large.txt");
    std::fs::write(&path, &data).unwrap();
    let mut picker = unindexed_picker(&root);
    // Put the large file last and rank the other two in descending size order.
    for i in 0..3 {
        let (_, file) = picker.get_file_mut(i).unwrap();
        file.modification_frecency_score = 0;
        file.access_frecency_score = i16::try_from(file.size).unwrap_or(0);
    }
    let mut options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        casing: Some(Casing::Sensitive),
        ..Default::default()
    };
    let missing = parse_grep_query("updated");
    assert!(picker.grep(&missing, &options).matches.is_empty());
    data[7..15].copy_from_slice(b"updated\n");
    let modified = path.metadata().unwrap().modified().unwrap();
    let replacement = root.path().join("replacement.txt");
    let mut output = std::fs::File::create(&replacement).unwrap();
    output.write_all(&data).unwrap();
    output.set_modified(modified).unwrap();
    drop(output);
    std::fs::rename(replacement, path).unwrap();
    assert_eq!(picker.grep(&missing, &options).matches.len(), 1);
    let uppercase = parse_grep_query("Needle");
    assert!(picker.grep(&uppercase, &options).matches.is_empty());
    options.casing = Some(Casing::Insensitive);
    assert_eq!(picker.grep(&uppercase, &options).matches.len(), 3);
    let query = parse_grep_query("needle");
    let result = picker.grep(&query, &options);
    assert_eq!(result.files.len(), 3);
    for (i, name) in ["medium.txt", "small.txt", "large.txt"].iter().enumerate() {
        assert_eq!(result.files[i].file_name(&picker), *name);
        assert_eq!(result.matches[i].file_index, i);
    }
    options.page_limit = 2;
    let page = picker.grep(&query, &options);
    assert_eq!(page.matches.len(), 2);
    assert_eq!(page.files[1].file_name(&picker), "small.txt");
    assert_eq!(page.next_file_offset, 2);

    options.abort_signal = Some(std::sync::Arc::new(AtomicBool::new(true)));
    let first = picker.grep(&query, &options);
    assert_eq!(first.matches.len(), 1);
    assert_eq!(first.files[0].file_name(&picker), "medium.txt");
    assert_eq!(first.next_file_offset, 1);
    options.file_offset = first.next_file_offset;
    options.abort_signal = None;
    let remaining = picker.grep(&query, &options);
    assert_eq!(remaining.matches.len(), 2);
    assert_eq!(remaining.files[0].file_name(&picker), "small.txt");
    assert_eq!(remaining.files[1].file_name(&picker), "large.txt");
    assert_eq!(remaining.next_file_offset, 0);
}

#[test]
fn regex_highlights_stop_before_the_end_of_the_displayed_line() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("hit.txt"), b"hit more").unwrap();
    let options = GrepSearchOptions {
        mode: GrepMode::Regex,
        ..Default::default()
    };
    let picker = unindexed_picker(&root);
    let result = picker.grep(&parse_grep_query("hit|$"), &options);
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].match_byte_offsets.as_slice(), [(0, 3)]);
}

#[test]
fn highlights_and_context_keep_byte_positions_across_modes() {
    let root = tempfile::tempdir().unwrap();
    let prefix = "before\r\n\r\n";
    let mut source = format!("{prefix}λ aAaAa 🦀").into_bytes();
    source.extend_from_slice(b"\xff\r\nnext\r\nlast\xe2\x82");
    std::fs::write(root.path().join("match.txt"), source).unwrap();
    let picker = unindexed_picker(&root);

    for mode in [Some(GrepMode::PlainText), Some(GrepMode::Regex), None] {
        let options = GrepSearchOptions {
            mode: mode.unwrap_or(GrepMode::PlainText),
            before_context: 4,
            after_context: 4,
            casing: Some(Casing::Insensitive),
            ..Default::default()
        };
        let query = parse_grep_query("AaA");
        let result = if mode.is_some() {
            picker.grep(&query, &options)
        } else {
            picker.multi_grep(&["AaA", "Missing"], &[], &options)
        };
        assert_eq!(result.matches.len(), 1, "{mode:?}");
        let hit = &result.matches[0];
        assert_eq!(hit.line_number, 3);
        assert_eq!(hit.line_content, "λ aAaAa 🦀\u{fffd}");
        assert_eq!(hit.byte_offset, prefix.len() as u64);
        assert_eq!(hit.col, 3);
        assert_eq!(hit.context_before, ["before", ""]);
        assert_eq!(hit.context_after, ["next", "last\u{fffd}"]);
        let expected: &[(u32, u32)] = if mode == Some(GrepMode::PlainText) {
            &[(3, 6), (4, 7), (5, 8)]
        } else {
            &[(3, 6)]
        };
        assert_eq!(hit.match_byte_offsets.as_slice(), expected, "{mode:?}");
    }
}

#[test]
fn invalid_regex_error_survives_empty_literal_prefilter() {
    let root = tempfile::tempdir().unwrap();
    for index in 0..128 {
        std::fs::write(
            root.path().join(format!("file_{index}.txt")),
            "ordinary text",
        )
        .unwrap();
    }
    std::fs::write(root.path().join("file_0.txt"), "Qq marker").unwrap();
    std::fs::write(root.path().join("file_1.txt"), "Zz marker").unwrap();
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let query = parse_grep_query("QqZz(");
    let options = GrepSearchOptions {
        mode: GrepMode::Regex,
        ..Default::default()
    };
    let before = picker.grep(&query, &options);
    assert!(before.matches.is_empty());
    assert!(before.regex_fallback_error.is_some());

    index_fixture(&mut picker);
    let after = picker.grep(&query, &options);
    assert!(after.matches.is_empty());
    assert_eq!(after.total_files_searched, 0);
    assert!(after.regex_fallback_error.is_some());
}

#[test]
fn sparse_matches_after_empty_batches_preserve_pagination() {
    // The same 512 candidates exercise both small-tree and selective batching.
    for total in [512, 1536] {
        check_sparse_pages(total);
    }
}

fn check_sparse_pages(total: usize) {
    let root = tempfile::tempdir().unwrap();
    for index in 0..total {
        let extension = if index < 512 { "rs" } else { "png" };
        let path = root.path().join(format!("file_{index}.{extension}"));
        let content = if [32, 100, 180, 240].contains(&index) {
            "needle\n"
        } else if index == 479 {
            "early\n"
        } else {
            "ordinary content\n"
        };
        std::fs::write(&path, content).unwrap();
        // `File::open` is read-only and Windows requires write access to set file times.
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(1_700_000_000 + index as u64),
            ))
            .unwrap();
    }
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();

    #[cfg(unix)]
    if total == 512 {
        // On one worker, missing the first 12 files used to schedule the entire remaining tree.
        let options = GrepSearchOptions {
            mode: GrepMode::PlainText,
            page_limit: 1,
            ..Default::default()
        };
        let page = on_one_worker(&picker, |ctx| {
            grep_search(ctx, &parse_grep_query("early"), &options)
        });
        assert_eq!(page.next_file_offset, 33);
        let cached = picker
            .cache_budget()
            .cached_count
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(cached, page.next_file_offset);
    }

    for mode in [GrepMode::PlainText, GrepMode::Regex] {
        let query = parse_grep_query("needle *.rs");
        let mut options = GrepSearchOptions {
            mode,
            page_limit: usize::MAX,
            ..Default::default()
        };
        let result = picker.grep(&query, &options);
        let expected: Vec<_> = result
            .files
            .iter()
            .map(|file| file.relative_path(&picker))
            .collect();
        assert_eq!(expected.len(), 4);
        assert_eq!(result.filtered_file_count, 512);

        for limit in [1, 3] {
            options.page_limit = limit;
            options.file_offset = 0;
            let mut actual = Vec::new();
            loop {
                let page = picker.grep(&query, &options);
                assert!(page.files.len() <= limit);
                actual.extend(page.files.iter().map(|file| file.relative_path(&picker)));
                assert_eq!(page.total_files, total);
                if page.next_file_offset == 0 {
                    break;
                }
                assert!(page.next_file_offset > options.file_offset);
                options.file_offset = page.next_file_offset;
            }
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn definition_only_keeps_unknown_language_files_out_of_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("docs.txt"), "Needle\n").unwrap();
    std::fs::write(dir.path().join("definition.rs"), "fn Needle() {}\n").unwrap();
    std::fs::write(dir.path().join("example.rb"), "class Needle\n").unwrap();
    std::fs::write(dir.path().join("example.hs"), "Needle :: Int\n").unwrap();
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: dir.path().to_string_lossy().into_owned(),
        enable_content_indexing: false,
        enable_mmap_cache: false,
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let parser = fff_query_parser::QueryParser::new(fff_query_parser::AiGrepConfig);
    let regular = picker.grep(
        &parser.parse("Needle"),
        &GrepSearchOptions {
            mode: GrepMode::PlainText,
            ..Default::default()
        },
    );
    assert_eq!(regular.matches.len(), 4);
    for mode in [GrepMode::PlainText, GrepMode::Regex, GrepMode::Fuzzy] {
        let options = GrepSearchOptions {
            mode,
            classify_definitions: DefinitionMode::DefinitionOnly,
            time_budget_ms: 0,
            ..Default::default()
        };
        for raw in [
            "docs.txt Needle",
            "missing.rs Needle",
            "*.txt Needle",
            "*.hs Needle",
            "*.rb Needle",
        ] {
            let parsed = parser.parse(raw);
            let result = picker.grep(&parsed, &options);
            assert!(result.matches.is_empty(), "{raw}");
            assert_eq!(result.filtered_file_count, 0, "{raw}");
            assert_eq!(result.total_files_searched, 0, "{raw}");
            assert_eq!(result.next_file_offset, 0, "{raw}");
        }
        let parsed = parser.parse("Needle");
        let result = picker.grep(&parsed, &options);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.filtered_file_count, 1);
        assert!(result.matches[0].is_definition);
    }
}

#[test]
fn definition_only_keeps_empty_scopes_while_usage_only_retries() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "fn Needle() {}\nNeedle();\n*.txt Needle\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("b.txt"), "unrelated\n").unwrap();
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: dir.path().to_string_lossy().into_owned(),
        enable_content_indexing: false,
        enable_mmap_cache: false,
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let parser = fff_query_parser::QueryParser::new(fff_query_parser::AiGrepConfig);
    for mode in [GrepMode::PlainText, GrepMode::Regex, GrepMode::Fuzzy] {
        let options = GrepSearchOptions {
            mode,
            classify_definitions: DefinitionMode::DefinitionOnly,
            time_budget_ms: 0,
            ..Default::default()
        };
        for raw in ["missing.rs Needle", "*.txt Needle", "!*.rs Needle"] {
            let result = picker.grep(&parser.parse(raw), &options);
            assert!(result.matches.is_empty(), "{mode:?}: {raw}");
            assert_eq!(result.next_file_offset, 0);
            assert!(!result.literal_fallback);
        }
    }

    // usage_only is public API: it keeps the path and literal retries of unfiltered grep.
    let options = GrepSearchOptions {
        classify_definitions: DefinitionMode::UsageOnly,
        time_budget_ms: 0,
        ..Default::default()
    };
    let lines = |raw: &str| {
        let result = picker.grep(&parser.parse(raw), &options);
        let lines: Vec<u64> = result.matches.iter().map(|m| m.line_number).collect();
        (lines, result.literal_fallback)
    };
    assert_eq!(lines("missing.rs Needle"), (vec![2, 3], false));
    assert_eq!(lines("*.txt Needle"), (vec![3], true));
    assert_eq!(lines("!*.rs Needle"), (vec![], false));
}

#[test]
fn deadlines_resume_after_a_completed_file_and_allow_one_plain_hit() {
    use super::grep::{FileSearch, perform_grep};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = tempfile::tempdir().unwrap();
    for i in 0..24 {
        std::fs::write(root.path().join(format!("{i}.txt")), "a").unwrap();
    }
    let picker = unindexed_picker(&root);
    on_one_worker(&picker, |ctx| {
        let hit = grep_search(ctx, &parse_grep_query("a"), &GrepSearchOptions::default())
            .matches
            .pop()
            .unwrap();
        for (strategy, enforce, ms, hits) in [
            (FileSearch::WholeFile, false, 1, 0),
            (FileSearch::WholeFile, false, 1, 1),
            (FileSearch::WholeFile, false, 1, 2),
            (FileSearch::WholeFile, true, 1, 0),
            (FileSearch::Fuzzy, false, 1, 0),
            (FileSearch::Fuzzy, true, u64::MAX, 0),
        ] {
            let fuzzy = matches!(strategy, FileSearch::Fuzzy);
            let options = GrepSearchOptions {
                enforce_time_budget: enforce,
                time_budget_ms: ms,
                file_offset: 2,
                ..Default::default()
            };
            let (mut files, count) =
                prefilter::prefilter_files(picker.get_files(), &[], None, 0, &options, ctx.arenas);
            let visits = AtomicUsize::new(0);
            let result = perform_grep(&mut files, &options, ctx, count, strategy, |_, _| {
                let i = visits.fetch_add(1, Ordering::Relaxed);
                if i == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                }
                if i < hits {
                    vec![hit.clone()]
                } else {
                    Vec::new()
                }
            });
            let n = visits.into_inner();
            assert_eq!(result.matches.len(), hits);
            assert_eq!(result.total_files_searched, n);
            if ms > 1 || !(fuzzy || enforce || hits > 1) {
                assert_eq!(n, 22);
                assert_eq!(result.next_file_offset, 0);
            } else {
                if fuzzy {
                    assert_eq!(n, 1);
                } else {
                    assert!((2..22).contains(&n));
                }
                assert_eq!(result.next_file_offset, n + 2);
            }
        }
    });
}

#[test]
fn pagination_keeps_unreturned_files_before_abort() {
    let file = crate::types::FileItem::new_raw(0, 1, 0, None, false);
    let counts = [0, 1, 0, 3, 2, 0, 1];
    let hit = GrepMatch {
        file_index: usize::MAX,
        line_number: 1,
        col: 4,
        byte_offset: 0,
        line_content: "\u{2003}\tneedle".into(),
        match_byte_offsets: smallvec::smallvec![(2, 4), (4, 10)],
        fuzzy_score: None,
        is_definition: false,
        context_before: vec![" before".into()],
        context_after: vec!["\tafter".into()],
    };

    for stop in 1..=counts.len() {
        for page_limit in [0, 1, 2, 4, 5, 7, usize::MAX] {
            let options = GrepSearchOptions {
                file_offset: 10,
                page_limit,
                trim_whitespace: true,
                ..Default::default()
            };
            let mut cursor = 0;
            let mut hits = Vec::new();
            let mut files = 0;
            while cursor < stop && hits.len() < page_limit.max(1) {
                let n = counts[cursor];
                hits.extend(std::iter::repeat_n(files, n));
                files += usize::from(n > 0);
                cursor += 1;
            }
            let mut result = GrepResult::empty(17, 17);
            for start in (0..counts.len()).step_by(3) {
                let batch = counts
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(3)
                    .filter(|(_, n)| **n > 0)
                    .map(|(i, &n)| (i, &file, vec![hit.clone(); n]))
                    .collect();
                let skipped = if stop <= start + 3 { stop } else { usize::MAX };
                if result.append_batch(batch, &options, counts.len(), skipped) {
                    break;
                }
            }
            let next = if cursor < counts.len() {
                10 + cursor
            } else {
                0
            };
            assert_eq!(result.next_file_offset, next);
            assert_eq!(result.files_with_matches, files);
            assert_eq!(result.files.len(), files);
            assert_eq!(result.matches.len(), hits.len());
            for (m, index) in result.matches.iter().zip(hits) {
                assert_eq!(m.file_index, index);
                assert_eq!(m.line_content, "needle");
                assert_eq!(m.col, 0);
                assert_eq!(&m.match_byte_offsets[..], &[(0, 0), (0, 6)]);
                assert_eq!(m.context_before, ["before"]);
                assert_eq!(m.context_after, ["after"]);
            }
        }
    }

    // Neither a full page nor an abort should reserve space for a discarded file.
    for (page_limit, first_skipped) in [(1, 2), (usize::MAX, 1)] {
        let options = GrepSearchOptions {
            page_limit,
            ..Default::default()
        };
        let mut result = GrepResult::default();
        let batch = vec![
            (0, &file, vec![hit.clone()]),
            (1, &file, vec![hit.clone(); 64]),
        ];
        assert!(result.append_batch(batch, &options, 2, first_skipped));
        assert_eq!(result.matches.len(), 1);
        assert!(result.matches.capacity() < 64);
    }
}

#[cfg(unix)]
#[test]
fn an_empty_filtered_page_bounds_the_literal_retry_probe() {
    let root = tempfile::tempdir().unwrap();
    for name in ["a.rs", "b.rs", "c.rs"] {
        std::fs::write(root.path().join(name), "fn Needle() {}\n").unwrap();
    }
    let picker = unindexed_picker(&root);
    let query = parse_grep_query("Needle *.rs");
    on_one_worker(&picker, |ctx| {
        for (mode, reads) in [
            (DefinitionMode::DefinitionOnly, 0),
            (DefinitionMode::UsageOnly, 1),
        ] {
            let options = GrepSearchOptions {
                file_offset: 3,
                classify_definitions: mode,
                ..Default::default()
            };
            let result = grep_search(ctx, &query, &options);
            assert!(!result.literal_fallback && result.matches.is_empty());
            assert_eq!(cached(&picker).0, reads);
        }
    });
}

#[test]
fn an_empty_usage_page_cannot_retry_as_raw_text_when_a_definition_matched() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("code.rs"), "fn Needle() {}\n").unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(root.path().join(name), "Needle *.rs\nMissing *.rs\n").unwrap();
    }
    let picker = unindexed_picker(&root);
    let query = parse_grep_query("Needle *.rs");
    let mut options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        classify_definitions: DefinitionMode::Classify,
        ..Default::default()
    };
    let result = picker.grep(&query, &options);
    assert!(!result.literal_fallback);
    assert_eq!(result.matches.len(), 1);
    assert!(result.matches[0].is_definition);

    options.classify_definitions = DefinitionMode::UsageOnly;
    for start in [0, 1] {
        options.file_offset = start;
        let usages = picker.grep(&query, &options);
        assert!(!usages.literal_fallback && usages.matches.is_empty());
        let raw = picker.grep(&parse_grep_query("Missing *.rs"), &options);
        assert!(raw.literal_fallback && !raw.matches.is_empty());
        assert!(raw.matches.iter().all(|m| m.line_content == "Missing *.rs"));
    }
}

#[test]
fn filtered_match_limits_keep_late_definitions_and_pagination() {
    let root = tempfile::tempdir().unwrap();
    let source = format!(
        "{}  fn NeedleFirst() {{}}\n  fn NeedleSecond() {{}}\n",
        "  Needle();\n".repeat(50)
    );
    for index in 0..3 {
        std::fs::write(root.path().join(format!("file{index}.rs")), &source).unwrap();
    }
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        watch: false,
        enable_mmap_cache: false,
        enable_content_indexing: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let query = parse_grep_query("Needle");
    for mode in [
        Some(GrepMode::PlainText),
        Some(GrepMode::Regex),
        Some(GrepMode::Fuzzy),
        None,
    ] {
        for definition_mode in [
            DefinitionMode::Off,
            DefinitionMode::Classify,
            DefinitionMode::DefinitionOnly,
            DefinitionMode::UsageOnly,
        ] {
            let mut options = GrepSearchOptions {
                classify_definitions: definition_mode,
                mode: mode.unwrap_or(GrepMode::PlainText),
                max_matches_per_file: 1,
                page_limit: 1,
                before_context: 1,
                after_context: 1,
                trim_whitespace: true,
                time_budget_ms: 0,
                ..Default::default()
            };
            let mut seen = std::collections::HashSet::new();
            loop {
                let result = if mode.is_some() {
                    picker.grep(&query, &options)
                } else {
                    picker.multi_grep(&["Needle", "Absent"], &[], &options)
                };
                assert_eq!(result.matches.len(), 1, "{mode:?} {definition_mode:?}");
                let matched = &result.matches[0];
                let definition_only = definition_mode == DefinitionMode::DefinitionOnly;
                assert_eq!(matched.line_number, if definition_only { 51 } else { 1 });
                assert_eq!(matched.is_definition, definition_only);
                assert!(!matched.line_content.starts_with(' '));
                if mode != Some(GrepMode::Fuzzy) {
                    assert_eq!(matched.context_after.len(), 1);
                    assert_eq!(matched.context_before.len(), usize::from(definition_only));
                }
                assert!(seen.insert(result.files[matched.file_index].relative_path(&picker)));
                if result.next_file_offset == 0 {
                    break;
                }
                assert!(result.next_file_offset > options.file_offset);
                options.file_offset = result.next_file_offset;
            }
            assert_eq!(seen.len(), 3);
        }
    }
}

#[test]
fn definition_line_limit_uses_source_bytes_before_display_changes() {
    let root = tempfile::tempdir().unwrap();
    let declaration = "fn Needle() {}";
    let prefix = format!("{declaration} //");
    let unicode = format!(
        "{prefix}{}{}",
        "é".repeat((256 - prefix.len()) / 2),
        " ".repeat((256 - prefix.len()) % 2)
    );
    assert_eq!(unicode.len(), 256);
    let lines = [
        (format!("{declaration:<255}"), true),
        (format!("{declaration:<256}"), true),
        (format!("{declaration:<257}"), false),
        (format!("{declaration:<1024}"), false),
        (unicode.clone(), true),
        (format!("{unicode} "), false),
        (format!("{declaration:>256}"), true),
        (format!("{declaration:>257}"), false),
        (declaration.into(), true),
    ];
    for (filename, ending) in [("lf.rs", "\n"), ("crlf.rs", "\r\n")] {
        let source: String = lines
            .iter()
            .map(|(line, _)| format!("{line}{ending}"))
            .collect();
        std::fs::write(root.path().join(filename), source).unwrap();
    }
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        watch: false,
        enable_mmap_cache: false,
        enable_content_indexing: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let query = parse_grep_query("Needle");
    for mode in [
        Some(GrepMode::PlainText),
        Some(GrepMode::Regex),
        Some(GrepMode::Fuzzy),
        None,
    ] {
        for definition_mode in [
            DefinitionMode::Off,
            DefinitionMode::Classify,
            DefinitionMode::DefinitionOnly,
            DefinitionMode::UsageOnly,
        ] {
            for trim_whitespace in [false, true] {
                let options = GrepSearchOptions {
                    classify_definitions: definition_mode,
                    mode: mode.unwrap_or(GrepMode::PlainText),
                    max_matches_per_file: 0,
                    page_limit: usize::MAX,
                    trim_whitespace,
                    time_budget_ms: 0,
                    ..Default::default()
                };
                let result = if mode.is_some() {
                    picker.grep(&query, &options)
                } else {
                    picker.multi_grep(&["Needle", "Absent"], &[], &options)
                };
                let expected = lines
                    .iter()
                    .filter(|(_, definition)| definition_mode.retains(*definition))
                    .count();
                assert_eq!(
                    result.matches.len(),
                    expected * 2,
                    "{mode:?} {definition_mode:?}"
                );
                for matched in &result.matches {
                    let (_, definition) = &lines[matched.line_number as usize - 1];
                    assert!(definition_mode.retains(*definition));
                    assert_eq!(
                        matched.is_definition,
                        definition_mode.is_enabled() && *definition,
                        "{mode:?} {definition_mode:?}: line {}",
                        matched.line_number
                    );
                }
            }
        }
    }
}

#[test]
fn multiline_plain_text_includes_only_the_requested_rows() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("rows.txt"),
        "before\n  head\nmid\ntail\nend\nlast",
    )
    .unwrap();
    let picker = unindexed_picker(&root);
    let query = parse_grep_query(r"head\nmid\ntail");
    for after in [0, 1, 3] {
        let options = GrepSearchOptions {
            mode: GrepMode::PlainText,
            after_context: after,
            ..Default::default()
        };
        let hits = picker.grep(&query, &options).matches;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_number, 2);
        assert_eq!(hits[0].match_byte_offsets.as_slice(), [(2, 6)]);
        let count = if after == 0 { 2 } else { after };
        assert_eq!(hits[0].context_after, ["mid", "tail", "end"][..count]);
    }
}

#[test]
fn multiline_regex_context_keeps_match_rows_before_following_rows() {
    let root = tempfile::tempdir().unwrap();
    let text = "first\r\n\r\nhead\r\nmid\r\ntail\r\nnext\nlast";
    std::fs::write(root.path().join("rows.txt"), text).unwrap();
    let picker = unindexed_picker(&root);
    let query = parse_grep_query(r"head\r?\nmid\r?\ntail");
    for context in 0..=2 {
        let options = GrepSearchOptions {
            mode: GrepMode::Regex,
            before_context: context,
            after_context: context,
            ..Default::default()
        };
        let hits = picker.grep(&query, &options).matches;
        assert_eq!(hits.len(), 1);
        let hit = &hits[0];
        assert_eq!(hit.line_content, "head");
        assert_eq!(hit.line_number, 3);
        assert_eq!(hit.match_byte_offsets.as_slice(), &[(0, 4)]);
        assert_eq!(hit.context_before, ["first", ""][2 - context..]);
        assert_eq!(
            hit.context_after,
            ["mid", "tail", "next", "last"][..2 + context]
        );
    }
}

#[test]
fn definition_line_limit_counts_only_the_first_multiline_regex_line() {
    let root = tempfile::tempdir().unwrap();
    for length in [256, 257, 1024] {
        let declaration = "fn Needle() {}";
        let source = format!("{declaration:<length$}\r\n{}\r\n", "x".repeat(300));
        std::fs::write(root.path().join(format!("line{length}.rs")), source).unwrap();
    }
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        watch: false,
        enable_mmap_cache: false,
        enable_content_indexing: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let result = picker.grep(
        &parse_grep_query(r"Needle[^\n]*\nxxx"),
        &GrepSearchOptions {
            mode: GrepMode::Regex,
            classify_definitions: DefinitionMode::DefinitionOnly,
            time_budget_ms: 0,
            ..Default::default()
        },
    );
    assert!(result.regex_fallback_error.is_none());
    assert_eq!(result.matches.len(), 1);
    let matched = &result.matches[0];
    assert_eq!(
        result.files[matched.file_index].relative_path(&picker),
        "line256.rs"
    );
    assert_eq!(matched.line_content.len(), 256);
    assert!(matched.is_definition);
    assert!(!matched.context_after.is_empty());
}

#[test]
fn test_replace_newline_escapes() {
    for text in [
        "",
        "hello world",
        r"foo\\nvim-data",
        r"foo\\\\nbar",
        r#"format!("{}\\AppData\\Local\\nvim-data","#,
    ] {
        assert_eq!(replace_newline_escapes(text), None);
    }
    // The first newline offset is in bytes, even after multibyte text and escaped slashes.
    for (text, output, first) in [
        (r"\n", "\n", 0),
        (r"foo\nbar", "foo\nbar", 3),
        (r"foo\\\nbar", "foo\\\\\nbar", 5),
        (r"a\nb\nc", "a\nb\nc", 1),
        (r"é\\n\n文\n", "é\\\\n\n文\n", 5),
    ] {
        assert_eq!(
            replace_newline_escapes(text),
            Some((output.to_string(), first))
        );
    }
}

#[test]
fn unicode_highlights_keep_the_fuzzy_grep_column() {
    let root = tempfile::tempdir().unwrap();
    let line = "雪🦀/Café_needle.rs";
    std::fs::write(root.path().join("data.txt"), line).unwrap();
    let picker = unindexed_picker(&root);
    let options = GrepSearchOptions {
        mode: GrepMode::Fuzzy,
        ..Default::default()
    };
    for word in ["needle", "Café"] {
        let result = picker.grep(&parse_grep_query(word), &options);
        assert_eq!(result.matches.len(), 1, "{word}");
        let hit = &result.matches[0];
        let start = line.find(word).unwrap();
        assert_eq!(hit.col, start);
        assert_eq!(
            hit.match_byte_offsets.as_slice(),
            [(start as u32, (start + word.len()) as u32)]
        );
    }
}

#[test]
fn fuzzy_grep_scores_matching_lines_in_file_order() {
    let root = tempfile::tempdir().unwrap();
    let data = b"\xff\n\nsche\r\nscXXma\nschema\n  schema: String,\npub fn validate_schema() {}\n\
        fieldSchema\nschema1\nit has ema in it\nhello world foo bar";
    std::fs::write(root.path().join("data.txt"), data).unwrap();
    let picker = unindexed_picker(&root);
    let find = |term, casing, limit| {
        let options = GrepSearchOptions {
            mode: GrepMode::Fuzzy,
            casing: Some(casing),
            max_matches_per_file: limit,
            ..Default::default()
        };
        picker.grep(&parse_grep_query(term), &options).matches
    };
    let hits = find("schema", Casing::Insensitive, 0);
    let scores: Vec<_> = hits
        .iter()
        .map(|h| (h.line_number, h.fuzzy_score.unwrap()))
        .collect();
    assert_eq!(
        scores,
        [
            (3, 58),
            (4, 56),
            (5, 196),
            (6, 100),
            (7, 100),
            (8, 92),
            (9, 96)
        ]
    );
    assert_eq!(hits[0].byte_offset, 3);
    assert_eq!(hits[0].line_content, "sche");
    assert_eq!(hits[1].match_byte_offsets.as_slice(), [(0, 2), (4, 6)]);
    assert_eq!(
        find("schema", Casing::Sensitive, 0)[5].fuzzy_score,
        Some(96)
    );
    let first = find("schema", Casing::Insensitive, 1);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].line_number, 3);
    assert!(
        find("shcema", Casing::Insensitive, 0)
            .iter()
            .any(|h| h.line_content == "schema")
    );
}

#[test]
fn fuzzy_grep_filters_scores_density_and_gaps_at_the_cutoffs() {
    let options = GrepSearchOptions {
        mode: GrepMode::Fuzzy,
        ..Default::default()
    };
    for (term, data, expected) in [
        ("ab", "a-b\na   b\na            b", &[1][..]),
        ("abc", "Ac\nBC\na  b\na b c\nabc", &[2, 4, 5]),
        (
            "abcde",
            "a      bcde\na       bcde\na b c d e\na b de",
            &[1, 4],
        ),
        ("abcdefghi", "a bc efg h\na b c d efghi", &[1]),
        // At exactly 45% (9/20) or 65% (13/20 with a typo), keep the match.
        (
            "abcdefghi",
            "abcd___________efghi\nabcd____________efghi",
            &[1],
        ),
        (
            "abcdefghijklmn",
            "abcdef_______ghijklm\nabcdef________ghijklm",
            &[1],
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("data.txt"), data).unwrap();
        let picker = unindexed_picker(&root);
        let hits = picker.grep(&parse_grep_query(term), &options).matches;
        assert_eq!(
            hits.iter().map(|h| h.line_number).collect::<Vec<_>>(),
            expected,
            "{term}"
        );
    }
}

#[test]
fn fuzzy_grep_keeps_unicode_case_variants() {
    for (query, word) in [("ä", "Ä"), ("σ", "Σ"), ("к", "К")] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("data.txt"), format!(" {word}!")).unwrap();
        let mut picker = unindexed_picker(&root);
        for indexed in [false, true] {
            if indexed {
                index_fixture(&mut picker);
            }
            let options = GrepSearchOptions {
                mode: GrepMode::Fuzzy,
                casing: Some(Casing::Insensitive),
                ..Default::default()
            };
            let hits = picker.grep(&parse_grep_query(query), &options).matches;
            assert_eq!(hits.len(), 1, "{query} indexed={indexed}");
            assert_eq!(hits[0].match_byte_offsets.as_slice(), [(1, 3)]);
        }
    }
}

#[test]
fn fuzzy_grep_rechecks_a_truncated_utf8_prefix() {
    let root = tempfile::tempdir().unwrap();
    let prefix = "x".repeat(511);
    let data = format!("{prefix}雪schema\nsche {prefix}schema\nschema {prefix}");
    std::fs::write(root.path().join("data.txt"), data).unwrap();
    let picker = unindexed_picker(&root);
    let options = GrepSearchOptions {
        mode: GrepMode::Fuzzy,
        ..Default::default()
    };
    let hits = picker.grep(&parse_grep_query("schema"), &options).matches;
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].line_number, 2);
    assert_eq!(hits[0].match_byte_offsets.as_slice(), [(0, 4)]);
    assert_eq!(hits[1].line_number, 3);
    assert_eq!(hits[1].match_byte_offsets.as_slice(), [(0, 6)]);
}

#[test]
fn test_multi_grep_search() {
    use crate::file_picker::{FilePicker, FilePickerOptions};
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();

    // File 1: has "GrepMode" and "GrepMatch"
    {
        let mut f = std::fs::File::create(dir.path().join("grep.rs")).unwrap();
        writeln!(f, "pub enum GrepMode {{").unwrap();
        writeln!(f, "    PlainText,").unwrap();
        writeln!(f, "    Regex,").unwrap();
        writeln!(f, "}}").unwrap();
        writeln!(f, "pub struct GrepMatch {{").unwrap();
        writeln!(f, "    pub line_number: u64,").unwrap();
        writeln!(f, "}}").unwrap();
    }

    // File 2: has "PlainTextMatcher" only
    {
        let mut f = std::fs::File::create(dir.path().join("matcher.rs")).unwrap();
        writeln!(f, "struct PlainTextMatcher {{").unwrap();
        writeln!(f, "    needle: Vec<u8>,").unwrap();
        writeln!(f, "}}").unwrap();
    }

    // File 3: no matches
    {
        let mut f = std::fs::File::create(dir.path().join("other.rs")).unwrap();
        writeln!(f, "fn main() {{").unwrap();
        writeln!(f, "    println!(\"hello\");").unwrap();
        writeln!(f, "}}").unwrap();
    }

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: dir.path().to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();

    let options = super::GrepSearchOptions {
        max_matches_per_file: 0,
        time_budget_ms: 0,
        ..Default::default()
    };
    let result = picker.multi_grep(
        &["GrepMode", "GrepMatch", "PlainTextMatcher"],
        &[],
        &options,
    );

    assert!(
        result.matches.len() >= 3,
        "Expected at least 3 matches, got {}",
        result.matches.len()
    );

    let has_grep_mode = result
        .matches
        .iter()
        .any(|m| m.line_content.contains("GrepMode"));
    let has_grep_match = result
        .matches
        .iter()
        .any(|m| m.line_content.contains("GrepMatch"));
    let has_plain_text_matcher = result
        .matches
        .iter()
        .any(|m| m.line_content.contains("PlainTextMatcher"));

    assert!(has_grep_mode, "Should find GrepMode");
    assert!(has_grep_match, "Should find GrepMatch");
    assert!(has_plain_text_matcher, "Should find PlainTextMatcher");

    assert_eq!(result.files.len(), 2, "Should match exactly 2 files");

    // Test with single pattern
    let result2 = picker.multi_grep(&["PlainTextMatcher"], &[], &options);
    assert_eq!(
        result2.matches.len(),
        1,
        "Single pattern should find 1 match"
    );

    // Test with empty patterns
    let result3 = picker.multi_grep(&[], &[], &options);
    assert_eq!(
        result3.matches.len(),
        0,
        "Empty patterns should find nothing"
    );
}

/// E2E: multiline grep (`\n` in query) and escaped-backslash literals (`\\n`)
/// through the full picker.grep pipeline, in both PlainText and Regex modes.
#[test]
fn test_grep_multiline_and_escaped_newline_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::path_utils::canonicalize(dir.path()).unwrap();

    // Content spanning two lines: "hello unicorn\nrainbow world"
    {
        let mut f = std::fs::File::create(base.join("multi.txt")).unwrap();
        writeln!(f, "hello unicorn").unwrap();
        writeln!(f, "rainbow world").unwrap();
    }
    // Content with a literal double backslash before "nvim": `C:\\Users\\nvim-data`
    {
        let mut f = std::fs::File::create(base.join("winpath.rs")).unwrap();
        writeln!(f, "let p = \"C:\\\\Users\\\\nvim-data\";").unwrap();
    }
    {
        let mut f = std::fs::File::create(base.join("noise.txt")).unwrap();
        writeln!(f, "nothing interesting here").unwrap();
    }

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();

    let options = crate::GrepSearchOptions {
        page_limit: 100,
        max_matches_per_file: 0,
        ..Default::default()
    };

    // 1. PlainText + `\n`: needle becomes a real newline, match spans two lines
    let query = super::parse_grep_query("unicorn\\nrainbow");
    let result = picker.grep(&query, &options);
    assert_eq!(
        result.files.len(),
        1,
        "multiline plaintext should match multi.txt"
    );
    assert_eq!(result.files[0].relative_path(&picker), "multi.txt");
    let m = &result.matches[0];
    assert_eq!(m.line_content, "hello unicorn");
    // Auto after-context: the rest of the matched span is returned
    assert_eq!(m.context_after, vec!["rainbow world"]);
    // First needle segment highlighted as the line suffix
    assert_eq!(m.match_byte_offsets.as_slice(), &[(6, 13)]);
    assert_eq!(m.col, 6);

    // 2. PlainText + `\\n`: literal backslash + n, must NOT be mangled to newline
    let query = super::parse_grep_query("\\\\nvim-data");
    let result = picker.grep(&query, &options);
    assert_eq!(
        result.files.len(),
        1,
        "escaped backslash should match winpath.rs literally"
    );
    assert_eq!(result.files[0].relative_path(&picker), "winpath.rs");
    assert!(result.matches[0].line_content.contains("\\\\nvim-data"));
    assert!(result.matches[0].context_after.is_empty());

    // 3. Regex + `\n`: goes through the MultiLine searcher strategy
    let regex_options = super::GrepSearchOptions {
        mode: super::GrepMode::Regex,
        ..options.clone()
    };
    let query = super::parse_grep_query("unicorn\\nrainbow");
    let result = picker.grep(&query, &regex_options);
    assert!(result.regex_fallback_error.is_none());
    assert_eq!(
        result.files.len(),
        1,
        "multiline regex should match multi.txt"
    );
    assert_eq!(result.files[0].relative_path(&picker), "multi.txt");
    let m = &result.matches[0];
    // Blob is normalized: single-line content + remaining lines as context
    assert_eq!(m.line_content, "hello unicorn");
    assert_eq!(m.context_after, vec!["rainbow world"]);
    // Highlight clamped to the visible first line
    assert_eq!(m.match_byte_offsets.as_slice(), &[(6, 13)]);
}

/// Regression test for issue #407: Live grep returns duplicate results
/// when the bigram candidate bitset has trailing bits set beyond
/// `base_file_count`. The bitset is rounded up to a multiple of 64 bits
/// so any trailing bit that happens to be set (e.g. from overlay data)
/// would previously map to an overflow file index, which was then also
/// unconditionally appended by the overflow loop, producing duplicates.
#[test]
fn test_grep_no_duplicates_with_overflow_trailing_bits() {
    let dir = tempfile::tempdir().unwrap();
    // Match the picker's internal dunce-canonicalize so paths passed to
    // on_create_or_modify resolve back to the same base_path on Windows.
    let base = crate::path_utils::canonicalize(dir.path()).unwrap();

    // Five base files: only three contain the pattern "unicorn".
    // We need some files WITHOUT the pattern so the bigrams for
    // "unicorn" aren't treated as ubiquitous (≥90% of files) and
    // dropped from the index during compress().
    let base_contents: &[(&str, &str)] = &[
        ("a.txt", "hello unicorn world"),
        ("b.txt", "another unicorn line"),
        ("c.txt", "one more unicorn here"),
        ("d.txt", "nothing special in here"),
        ("e.txt", "just some random content"),
    ];
    for (name, content) in base_contents {
        let mut f = std::fs::File::create(base.join(name)).unwrap();
        writeln!(f, "{}", content).unwrap();
    }

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    assert_eq!(picker.get_files().len(), 5);

    // Manually build a bigram index over the 5 base files.
    let base_count = 5usize;
    let consec_builder = BigramIndexBuilder::new(base_count);
    let skip_builder = BigramIndexBuilder::new(base_count);
    for (i, (_, content)) in base_contents.iter().enumerate() {
        consec_builder.add_file_content(&skip_builder, i, content.as_bytes());
    }
    let mut index = consec_builder.compress(Some(0));
    index.set_skip_index(skip_builder.compress(Some(0)));
    picker.set_bigram_index(index);

    // Add three overflow files (new after the bigram index was built),
    // all containing "unicorn".
    for name in ["f.txt", "g.txt", "h.txt"] {
        let path = base.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "overflow unicorn entry").unwrap();
        drop(f);
        picker.handle_create_or_modify(&path);
    }
    assert_eq!(picker.get_files().len(), 8);

    // Inject a trailing bit into the overlay at a file index that
    // corresponds to an overflow file (i.e. >= base_file_count=5 but
    // < bitset_word_size=64). Without the fix, the bigram-candidate
    // merge would set this bit in the bitset, and the bitset loop would
    // push files[6] while the overflow loop also appends files[5..]
    // which includes files[6], producing a duplicate.
    let overflow_rel = "g.txt"; // middle overflow file
    let overflow_abs = picker
        .get_files()
        .iter()
        .position(|f| f.relative_path(&picker) == overflow_rel)
        .expect("overflow file should be present");
    assert!(overflow_abs >= base_count);
    assert!(
        overflow_abs < 64,
        "index must fit in the single bitset word"
    );

    if let Some(overlay) = picker.bigram_overlay() {
        overlay
            .write()
            .modify_file(overflow_abs, b"overflow unicorn entry");
    }

    // Run a grep for "unicorn": six files match
    // (a, b, c in base + f, g, h in overflow).
    let query = super::parse_grep_query("unicorn");
    let options = super::GrepSearchOptions {
        max_file_size: MAX_FFFILE_SIZE,
        max_matches_per_file: 0,
        smart_case: true,
        casing: None,
        file_offset: 0,
        page_limit: 100,
        mode: super::GrepMode::PlainText,
        time_budget_ms: 0,
        enforce_time_budget: false,
        before_context: 0,
        after_context: 0,
        classify_definitions: Default::default(),
        trim_whitespace: false,
        abort_signal: Some(std::sync::Arc::new(AtomicBool::new(false))),
    };
    let result = picker.grep(&query, &options);

    // Collect the matched relative paths via the returned files list.
    let mut paths: Vec<String> = result
        .files
        .iter()
        .map(|f| f.relative_path(&picker))
        .collect();
    paths.sort();

    // Every file (base + overflow) should match exactly once.
    let mut dedup = paths.clone();
    dedup.dedup();
    assert_eq!(
        dedup, paths,
        "grep must not return duplicate results (issue #407): {:?}",
        paths
    );
    assert_eq!(
        paths,
        vec!["a.txt", "b.txt", "c.txt", "f.txt", "g.txt", "h.txt"],
    );

    // And the match count must equal the number of files (one line per
    // file). A duplicate entry in files_to_search would double-count
    // matches for the duplicated file.
    assert_eq!(
        result.matches.len(),
        6,
        "expected exactly one match per file, got {}",
        result.matches.len()
    );
}

/// Issue #756: an AI-mode regex query with an inline FilePath scope and
/// top-level alternation. The regex fragments are swallowed as bogus Glob
/// constraints, the constrained search finds nothing, and the literal/regex
/// fallback must NOT drop the FilePath scope — otherwise the `|` branch leaks
/// matches into files outside the pinned path.
#[test]
fn regex_fallback_keeps_file_path_scope_issue_756() {
    use fff_query_parser::{AiGrepConfig, QueryParser};
    let dir = tempfile::tempdir().unwrap();
    let base = crate::path_utils::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(base.join("scope")).unwrap();
    std::fs::write(
        base.join("scope").join("target.css"),
        "/* ---------- target ---------- */\n",
    )
    .unwrap();
    std::fs::write(
        base.join("outside.css"),
        "/* ---------- outside ---------- */\n",
    )
    .unwrap();

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();

    let options = crate::GrepSearchOptions {
        mode: super::GrepMode::Regex,
        smart_case: true,
        casing: None,
        max_matches_per_file: 80,
        page_limit: 100,
        ..Default::default()
    };

    let raw = r"scope/target.css ^/\* |^\s*/\* ----------";
    let query = QueryParser::new(AiGrepConfig).parse(raw);
    let result = picker.grep(&query, &options);
    let mut paths: Vec<String> = result
        .files
        .iter()
        .map(|f| f.relative_path(&picker))
        .collect();
    paths.sort();

    assert_eq!(
        paths,
        vec!["scope/target.css"],
        "regex fallback must not leak outside the FilePath scope"
    );

    let dir_query = QueryParser::new(AiGrepConfig).parse(r"scope/ ^/\* |^\s*/\* ----------");
    let dir_result = picker.grep(&dir_query, &options);
    let mut dir_paths: Vec<String> = dir_result
        .files
        .iter()
        .map(|f| f.relative_path(&picker))
        .collect();
    dir_paths.sort();
    assert_eq!(
        dir_paths,
        vec!["scope/target.css"],
        "regex query must stay within the PathSegment scope"
    );
}

#[test]
fn regex_alternation_with_path_scope_does_not_leak_issue_1036() {
    use fff_query_parser::{AiGrepConfig, GrepConfig, QueryParser};
    let dir = tempfile::tempdir().unwrap();
    let base = crate::path_utils::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(base.join("src")).unwrap();
    std::fs::create_dir(base.join("other")).unwrap();
    std::fs::write(base.join("src").join("a.txt"), "alpha\n").unwrap();
    std::fs::write(base.join("other").join("b.txt"), "foo\nbar\n").unwrap();

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();

    let options = crate::GrepSearchOptions {
        mode: super::GrepMode::Regex,
        smart_case: true,
        max_matches_per_file: 50,
        page_limit: 50,
        ..Default::default()
    };

    let empty_queries = [
        "src/ nomatch|foo",
        "src/ (nomatch|foo)",
        "src/ foo",
        "src/ nomatch|bar|foo",
        "src/*.txt nomatch|foo",
        "{src,lib} nomatch|foo",
        "*.rs nomatch|foo",
        "!*.txt nomatch|foo",
        "!other/ nomatch|foo",
        "!other nomatch|foo",
        "nonexistent/ nomatch|foo",
    ];

    for raw in empty_queries {
        for query in [
            QueryParser::new(AiGrepConfig).parse(raw),
            QueryParser::new(GrepConfig).parse(raw),
        ] {
            let result = picker.grep(&query, &options);
            assert!(
                result.matches.is_empty(),
                "expected no matches for `{raw}`, got {:?}",
                result
                    .files
                    .iter()
                    .map(|f| f.relative_path(&picker))
                    .collect::<Vec<_>>()
            );
            assert!(!result.literal_fallback, "unexpected fallback for `{raw}`");
        }
    }

    let file_scoped = QueryParser::new(AiGrepConfig).parse("src/a.txt nomatch|foo");
    let file_result = picker.grep(&file_scoped, &options);
    assert!(file_result.matches.is_empty());
    assert!(!file_result.literal_fallback);

    let in_scope = QueryParser::new(AiGrepConfig).parse("src/ alpha|foo");
    let result = picker.grep(&in_scope, &options);
    let paths: Vec<String> = result
        .files
        .iter()
        .map(|f| f.relative_path(&picker))
        .collect();
    assert_eq!(paths, vec!["src/a.txt"]);
}

#[test]
fn invalid_regex_in_scoped_query_keeps_scope_and_reports_error() {
    use fff_query_parser::{GrepConfig, QueryParser};
    let dir = tempfile::tempdir().unwrap();
    let base = crate::path_utils::canonicalize(dir.path()).unwrap();
    std::fs::write(base.join("outside.txt"), "literal *.rs [ text\n").unwrap();

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();

    let options = crate::GrepSearchOptions {
        mode: super::GrepMode::Regex,
        smart_case: true,
        max_matches_per_file: 50,
        page_limit: 50,
        ..Default::default()
    };

    let query = QueryParser::new(GrepConfig).parse("*.rs [");
    let result = picker.grep(&query, &options);
    assert!(!result.literal_fallback);
    assert!(result.matches.is_empty());
    assert!(
        result.regex_fallback_error.is_some(),
        "invalid regex in a scoped query must still report the regex compilation error"
    );
}

#[test]
fn regex_filepath_scope_enforced_with_bigram_index() {
    use fff_query_parser::{AiGrepConfig, QueryParser};
    let dir = tempfile::tempdir().unwrap();
    let base = crate::path_utils::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(base.join("src")).unwrap();
    std::fs::create_dir(base.join("other")).unwrap();
    std::fs::write(base.join("src").join("a.txt"), "alpha\n").unwrap();
    std::fs::write(base.join("other").join("b.txt"), "foo\nbar\n").unwrap();
    std::fs::write(
        base.join("other").join("c.txt"),
        "missing.css *.rs ^nomatch$\n",
    )
    .unwrap();
    std::fs::write(base.join("other").join("d.txt"), "filler one\n").unwrap();
    std::fs::write(base.join("other").join("e.txt"), "filler two\n").unwrap();

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();

    let builder = BigramIndexBuilder::new(picker.get_files().len());
    let skip = BigramIndexBuilder::new(picker.get_files().len());
    for (index, file) in picker.get_files().iter().enumerate() {
        let content = std::fs::read(base.join(file.relative_path(&picker))).unwrap();
        builder.add_file_content(&skip, index, &content);
    }
    picker.set_bigram_index(builder.compress(None));

    let regex_options = crate::GrepSearchOptions {
        mode: super::GrepMode::Regex,
        smart_case: true,
        max_matches_per_file: 50,
        page_limit: 50,
        ..Default::default()
    };

    // Existing FilePath excluded by bigram candidates must not strip FilePath and leak `other/b.txt`.
    let existing_scoped = QueryParser::new(AiGrepConfig).parse("src/a.txt nomatch|foo");
    let res = picker.grep(&existing_scoped, &regex_options);
    assert!(
        res.matches.is_empty(),
        "bigram exclusion must not strip FilePath"
    );

    // Nonexistent FilePath on initial regex pass must not broaden to `other/b.txt`.
    let missing_initial = QueryParser::new(AiGrepConfig).parse("nonexistent/a.txt nomatch|foo");
    let res = picker.grep(&missing_initial, &regex_options);
    assert!(
        res.matches.is_empty(),
        "missing FilePath must not broaden regex pass"
    );

    // Nonexistent FilePath kept in regex plaintext fallback must not be stripped and leak `other/c.txt`.
    let missing_fallback = QueryParser::new(AiGrepConfig).parse("missing.css *.rs ^nomatch$");
    let res = picker.grep(&missing_fallback, &regex_options);
    assert!(
        res.matches.is_empty(),
        "missing FilePath must not be stripped in regex fallback"
    );

    // Ordinary PlainText mode retains its FilePath retry behavior.
    let plain_options = crate::GrepSearchOptions {
        mode: super::GrepMode::PlainText,
        ..regex_options
    };
    let plain_query = QueryParser::new(AiGrepConfig).parse("missing.css foo");
    let plain_res = picker.grep(&plain_query, &plain_options);
    assert_eq!(plain_res.matches.len(), 1);
}

#[test]
fn multi_grep_keeps_files_for_a_pattern_without_bigrams() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::path_utils::canonicalize(dir.path()).unwrap();

    // Only a/b/c carry the ASCII needle, so its bigrams stay below the
    // ubiquity threshold that `compress` drops.
    let base_contents: &[(&str, &str)] = &[
        ("a.txt", "hello unicorn world"),
        ("b.txt", "another unicorn line"),
        ("c.txt", "one more unicorn here"),
        ("d.txt", "nothing special in here"),
        ("e.txt", "日本語のテキスト"),
        ("f.txt", "rainbow sky above"),
    ];
    for (name, content) in base_contents {
        let mut f = std::fs::File::create(base.join(name)).unwrap();
        writeln!(f, "{}", content).unwrap();
    }

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    assert_eq!(picker.get_files().len(), base_contents.len());

    let consec_builder = BigramIndexBuilder::new(base_contents.len());
    let skip_builder = BigramIndexBuilder::new(base_contents.len());
    for (i, (_, content)) in base_contents.iter().enumerate() {
        consec_builder.add_file_content(&skip_builder, i, content.as_bytes());
    }
    // Compressed as build_bigram_index does, so this is the production prefilter.
    let mut index = consec_builder.compress(None);
    index.set_skip_index(skip_builder.compress(Some(
        crate::index::bigram_filter::SKIP_INDEX_MIN_DENSITY_PCT,
    )));
    picker.set_bigram_index(index);

    let options = crate::GrepSearchOptions {
        mode: super::GrepMode::PlainText,
        smart_case: true,
        page_limit: 100,
        ..Default::default()
    };

    let grep = |patterns: &[&str]| -> (Vec<String>, usize) {
        let result = picker.multi_grep(patterns, &[], &options);
        let mut paths: Vec<String> = result
            .files
            .iter()
            .map(|f| f.relative_path(&picker))
            .collect();
        paths.sort();
        (paths, result.total_files_searched)
    };

    // The CJK needle has no printable-ASCII bigram, so nothing can be
    // prefiltered: every file is searched and e.txt is found.
    let (paths, searched) = grep(&["unicorn", "日本語"]);
    assert_eq!(paths, vec!["a.txt", "b.txt", "c.txt", "e.txt"]);
    assert_eq!(searched, base_contents.len());

    // Every pattern indexable: only the files carrying some pattern's
    // bigrams are searched, so the prefilter still narrows.
    let (paths, searched) = grep(&["unicorn", "rainbow"]);
    assert_eq!(paths, vec!["a.txt", "b.txt", "c.txt", "f.txt"]);
    assert_eq!(searched, 4);
    let (paths, searched) = grep(&["unicorn"]);
    assert_eq!(paths, vec!["a.txt", "b.txt", "c.txt"]);
    assert_eq!(searched, 3);
}

#[test]
fn metadata_only_revival_keeps_a_base_file_searchable() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("changed.txt");
    std::fs::write(&path, "old contents").unwrap();
    std::fs::write(temp.path().join("other.txt"), "diluted").unwrap();
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: temp.path().to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let base = BigramIndexBuilder::new(2);
    let skip = BigramIndexBuilder::new(2);
    base.add_file_content(&skip, 0, b"old contents");
    base.add_file_content(&skip, 1, b"diluted");
    let index = base.compress(Some(0));
    assert_eq!(index.query(b"different"), Some(vec![0]));
    picker.set_bigram_index(index);
    assert!(picker.remove_file_by_path(&path));
    std::fs::write(&path, "different text").unwrap();
    picker.handle_create_or_modify(&path).unwrap();
    let result = picker.grep(
        &super::parse_grep_query("different"),
        &GrepSearchOptions::default(),
    );
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.files[0].relative_path(&picker), "changed.txt");
}

#[test]
fn unwatched_search_picks_up_edits_and_deletions() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("changing.txt");
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(b"old_result").unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
        .unwrap();
    drop(file);
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let opts = GrepSearchOptions::default();
    let count = |text| picker.grep(&parse_grep_query(text), &opts).matches.len();
    assert_eq!(count("old_result"), 1);
    std::fs::write(&path, "new_result").unwrap();
    assert_eq!(count("old_result"), 0);
    assert_eq!(
        picker.multi_grep(&["new_result"], &[], &opts).matches.len(),
        1
    );
    std::fs::write(&path, "new").unwrap();
    assert_eq!(count("new_result"), 0);
    assert_eq!(count("new"), 1);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(count("old_result"), 0);
    assert_eq!(count("new"), 0);
}

#[cfg(unix)]
#[test]
fn symlink_swaps_after_collection_obey_the_picker_setting() {
    use crate::types::file_io::ScanFile;
    use std::{fs, os::unix::fs::symlink};

    for follow_symlinks in [false, true] {
        for cached in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            let dir = root.path().join("sub");
            let leaf = root.path().join("a.txt");
            fs::create_dir(&dir).unwrap();
            fs::write(&leaf, "initial").unwrap();
            fs::write(dir.join("b.txt"), "initial").unwrap();
            fs::write(other.path().join("b.txt"), "outside").unwrap();
            let mut picker = FilePicker::new(FilePickerOptions {
                base_path: root.path().to_string_lossy().into_owned(),
                follow_symlinks,
                enable_mmap_cache: true,
                watch: false,
                ..Default::default()
            })
            .unwrap();
            picker.collect_files().unwrap();
            let count = |query| {
                picker
                    .grep(&parse_grep_query(query), &GrepSearchOptions::default())
                    .matches
                    .len()
            };
            if cached {
                assert_eq!(count("initial"), 2);
            }
            fs::remove_file(&leaf).unwrap();
            fs::rename(&dir, other.path().join("old")).unwrap();
            // A moved directory preserves every child's identity and timestamps.
            symlink(other.path().join("old"), &dir).unwrap();
            assert_eq!(count("initial"), usize::from(follow_symlinks));
            fs::remove_file(&dir).unwrap();
            symlink(other.path().join("b.txt"), &leaf).unwrap();
            symlink(other.path(), &dir).unwrap();
            assert_eq!(count("outside"), if follow_symlinks { 2 } else { 0 });
            assert_eq!(count("initial"), 0);

            let mut buf = Vec::new();
            for file in &mut ScanFile::capture(picker.get_files()) {
                let bytes = file.read_for_index(
                    root.path(),
                    picker.arena_base_ptr(),
                    None,
                    follow_symlinks,
                    &mut buf,
                );
                assert_eq!(bytes.ok(), follow_symlinks.then_some(b"outside".as_slice()));
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn unwatched_search_notices_atomic_replacement_with_the_same_size_and_mtime() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("file.txt");
    let replacement = root.path().join("replacement");
    let write = |path: &std::path::Path, bytes: &[u8]| {
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(bytes).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
    };
    write(&path, b"before");
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let count = |text| {
        picker
            .grep(&parse_grep_query(text), &GrepSearchOptions::default())
            .matches
            .len()
    };
    assert_eq!(count("before"), 1);
    write(&replacement, b"after!");
    std::fs::rename(replacement, path).unwrap();
    assert_eq!(count("before"), 0);
    assert_eq!(count("after"), 1);
}

#[test]
fn indexed_regex_keeps_nonprintable_and_optional_alternatives() {
    let root = tempfile::tempdir().unwrap();
    for (i, text) in [
        "xa", "xk", "aa", "x\t", "xé", "xK", "xba", "xy", "xay", "xaay",
    ]
    .iter()
    .enumerate()
    {
        for copy in 0..2 {
            std::fs::write(root.path().join(format!("{i}-{copy}.txt")), text).unwrap();
        }
    }
    let plain = unindexed_picker(&root);
    let mut indexed = unindexed_picker(&root);
    index_fixture(&mut indexed);
    let options = GrepSearchOptions {
        mode: GrepMode::Regex,
        casing: Some(Casing::Insensitive),
        time_budget_ms: 0,
        ..Default::default()
    };
    let patterns = [r"x[a\t]", "x(?u:[aé])", "(?u:xk)", "x(.?a)", "x(a?){2}y"];
    let search = |picker: &FilePicker| {
        patterns.map(|pattern| {
            let hits = picker.grep(&parse_grep_query(pattern), &options);
            assert!(hits.regex_fallback_error.is_none(), "{pattern}");
            let mut lines: Vec<_> = hits.matches.into_iter().map(|m| m.line_content).collect();
            lines.sort_unstable();
            lines
        })
    };
    let expected = search(&plain);
    assert!(expected.iter().all(|lines| lines.len() >= 4));
    assert_eq!(search(&indexed), expected);
}

fn index_fixture(picker: &mut FilePicker) {
    let builder = BigramIndexBuilder::new(picker.get_files().len());
    let skip = BigramIndexBuilder::new(picker.get_files().len());
    for (index, file) in picker.get_files().iter().enumerate() {
        let content = std::fs::read(picker.base_path().join(file.relative_path(&*picker))).unwrap();
        builder.add_file_content(&skip, index, &content);
    }
    picker.set_bigram_index(builder.compress(None));
}

fn on_one_worker<'a, T: Send>(
    picker: &'a FilePicker,
    run: impl FnOnce(GrepContext<'a, '_>) -> T + Send,
) -> T {
    // FilePicker::grep enters the shared search pool, even inside another pool.
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| {
            run(GrepContext {
                picker,
                arenas: crate::index::layers::LayerViews::uniform(picker.arena_base_ptr()),
                overlay: None,
                abort_signal: &AtomicBool::new(false),
            })
        })
}

fn unindexed_picker(root: &tempfile::TempDir) -> FilePicker {
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.path().to_string_lossy().into_owned(),
        enable_content_indexing: false,
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    picker
}

#[cfg(unix)]
fn cached(picker: &FilePicker) -> (usize, u64) {
    use std::sync::atomic::Ordering;
    let budget = picker.cache_budget();
    (
        budget.cached_count.load(Ordering::Relaxed),
        budget.cached_bytes.load(Ordering::Relaxed),
    )
}

#[cfg(unix)]
#[test]
fn minified_files_only_reuse_matches_inside_real_fragments() {
    use crate::types::ContentCacheBudget;
    let root = tempfile::tempdir().unwrap();
    let mut data = vec![b'x'; 2 * 1024 * 1024 + 2];
    data[..11].copy_from_slice(b"X test test");
    data[512] = b'Q';
    let at = 96 * 1024 - 3;
    data[at..at + 8].copy_from_slice(b"LongWord");
    data[at + 8..at + 11].copy_from_slice(b"End");
    data.last_chunk_mut::<2>().unwrap().copy_from_slice(b"\r\n");
    let path = root.path().join("min.js");
    std::fs::write(&path, &data).unwrap();
    let mut picker = unindexed_picker(&root);
    picker.set_cache_budget(ContentCacheBudget::from_overrides(1, 1024, 0).unwrap());
    let options = GrepSearchOptions {
        casing: Some(Casing::Sensitive),
        max_file_size: data.len() as u64,
        max_matches_per_file: 1,
        ..Default::default()
    };
    let run = |term: &str| picker.grep(&parse_grep_query(term), &options).matches;
    let display = str::from_utf8(&data[..512]).unwrap();
    for query in ["LongWord", "LongWord", "Word"] {
        let hits = run(query);
        assert_eq!(hits.len(), 1);
        let hit = &hits[0];
        assert_eq!((hit.line_number, hit.byte_offset, hit.col), (1, 0, 0));
        assert_eq!(hit.line_content, display);
        assert!(hit.match_byte_offsets.is_empty());
        assert_eq!(cached(&picker), (1, 513 + 8));
    }
    let visible = run("test");
    assert_eq!(visible[0].col, 2);
    assert_eq!(visible[0].match_byte_offsets.as_slice(), &[(2, 6), (7, 11)]);
    assert_eq!(cached(&picker), (1, 513 + 8));
    assert!(run("QLongWord").is_empty());
    assert_eq!(run("LongWordEnd").len(), 1);
    assert!(run("longword").is_empty());
    assert_eq!(run("LongWord").len(), 1);
    data[at] = b'_';
    let replacement = root.path().join("changed");
    std::fs::write(&replacement, data).unwrap();
    std::fs::rename(replacement, path).unwrap();
    assert!(run("LongWord").is_empty());
}
