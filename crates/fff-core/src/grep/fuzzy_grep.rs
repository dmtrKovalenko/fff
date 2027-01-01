use super::grep::{FileSearch, GrepContext, perform_grep};
use super::sink::{strip_line_terminators, truncate_display_bytes};
use super::types::{GrepMatch, GrepResult, GrepSearchOptions};
use crate::match_offsets::byte_ranges;
use fff_grep::lines::LineStep;

pub(super) fn fuzzy_grep_search<'a>(
    grep_text: &str,
    files_to_search: &mut super::prefilter::RankedFiles<'a>,
    options: &GrepSearchOptions,
    ctx: GrepContext<'a, '_>,
    filtered_file_count: usize,
    case_insensitive: bool,
) -> GrepResult<'a> {
    let len = grep_text.len();
    let max_typos = (len / 3).min(2);
    let mut matcher = neo_frizbee::Matcher::new(
        grep_text,
        &neo_frizbee::Config {
            max_typos: Some(max_typos as u16),
            sort: neo_frizbee::SortStrategy::Unsorted,
            scoring: neo_frizbee::Scoring {
                exact_match_bonus: 100,
                prefix_bonus: 0,
                capitalization_bonus: if case_insensitive { 0 } else { 4 },
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let min_score = len.saturating_mul(8);
    let min_matched = len.saturating_sub(max_typos).max(1);
    let max_gaps = (len / 3).max(2);
    let limit = match options.max_matches_per_file {
        0 => usize::MAX,
        n => n,
    };
    let accepts = &byte_filter(grep_text, max_typos);
    let required = required_byte(grep_text, max_typos);

    perform_grep(
        files_to_search,
        options,
        ctx,
        filtered_file_count,
        FileSearch::Fuzzy,
        move |file, bytes| {
            if !accepts(bytes) {
                return Vec::new();
            }
            let lines = file_lines(bytes, min_matched, required);
            let hits = matcher.match_list_indices(&lines);
            // Limit the initial allocation because later filters can discard most hits.
            let mut matches = Vec::with_capacity(hits.len().min(limit).min(128));
            for mut matched in hits {
                if usize::from(matched.score) < min_score {
                    continue;
                }
                let line = &lines[matched.index as usize];
                let trimmed = truncate_display_bytes(line.text.as_bytes());
                let display = &line.text[..trimmed.len()];
                if display.len() < line.text.len() {
                    let Some(short) = matcher.match_one_indices(display, matched.index) else {
                        continue;
                    };
                    matched = short;
                }

                let indices = &mut matched.indices;
                if indices.len() < min_matched {
                    continue;
                }
                indices.reverse();
                debug_assert!(indices.is_sorted() && indices.len() <= len);
                // Delimiter-heavy identifiers need more room when every query character matched.
                let span = (indices[indices.len() - 1] - indices[0]) as usize + 1;
                let min_density = if indices.len() >= len { 45 } else { 65 };
                if indices.len() * 100 < min_density * span
                    || indices.windows(2).filter(|w| w[1] != w[0] + 1).count() > max_gaps
                {
                    continue;
                }
                let match_byte_offsets = byte_ranges(display, indices.iter().copied());
                let Some(is_definition) = options.classify_definitions.classify_match(
                    file,
                    line.text.as_bytes(),
                    &match_byte_offsets,
                    true,
                ) else {
                    continue;
                };
                matches.push(GrepMatch {
                    file_index: 0,
                    line_number: line.number,
                    col: match_byte_offsets.first().map_or(0, |r| r.0 as usize),
                    byte_offset: line.offset,
                    is_definition,
                    line_content: display.to_owned(),
                    match_byte_offsets,
                    fuzzy_score: Some(matched.score),
                    context_before: Vec::new(),
                    context_after: Vec::new(),
                });
                if matches.len() == limit {
                    break;
                }
            }
            matches
        },
    )
}

struct Line<'a> {
    text: &'a str,
    number: u64,
    offset: u64,
}

impl AsRef<str> for Line<'_> {
    fn as_ref(&self) -> &str {
        self.text
    }
}

fn byte_pairs(needle: &str) -> Vec<(u8, u8)> {
    let mut seen = [false; 256];
    let mut pairs = Vec::new();
    for ch in needle.chars() {
        let other = if ch.is_uppercase() {
            ch.to_lowercase().next()
        } else {
            ch.to_uppercase().next()
        }
        .unwrap_or(ch);
        // The matcher only swaps case for single characters of equal UTF-8 width.
        let mut a = [0; 4];
        let mut b = [0; 4];
        let original = ch.encode_utf8(&mut a).bytes();
        let opposite = other.encode_utf8(&mut b).bytes();
        for (byte, alt) in original.zip(opposite) {
            let used = &mut seen[byte.to_ascii_lowercase() as usize];
            if !*used {
                *used = true;
                pairs.push((byte, alt));
            }
        }
    }
    pairs
}

fn byte_filter(grep_text: &str, max_typos: usize) -> impl Fn(&[u8]) -> bool {
    let pairs = byte_pairs(grep_text);
    let required = pairs.len().saturating_sub(max_typos);

    move |bytes| {
        let mut needed = required;
        let mut rest = pairs.iter();
        while needed > 0
            && let Some(&(byte, alt)) = rest.next()
        {
            let found = if byte == alt {
                memchr::memchr(byte, bytes)
            } else {
                memchr::memchr2(byte, alt, bytes)
            };
            if found.is_some() {
                needed -= 1;
            } else if needed > rest.len() {
                return false;
            }
        }
        true
    }
}

// A byte that occurs more often than the typo budget must match at least once.
fn required_byte(query: &str, typos: usize) -> Option<u8> {
    if !query.is_ascii() {
        return None;
    }
    let mut counts = [0; 128];
    for byte in query.bytes().map(|b| b.to_ascii_lowercase()) {
        counts[byte as usize] += 1;
        if counts[byte as usize] > typos {
            return Some(byte);
        }
    }
    None
}

fn file_lines(bytes: &[u8], min_matched: usize, required: Option<u8>) -> Vec<Line<'_>> {
    let mut next = 0;
    let mut lines = Vec::with_capacity((bytes.len() / 40).max(64));
    // Validate once for normal text. A malformed line should not hide other lines.
    let text = std::str::from_utf8(bytes).ok();
    let mut stepper = LineStep::new(b'\n', 0, bytes.len());
    let mut number = 0;
    while let Some(range) = stepper.next_match(bytes) {
        number += 1;
        let start = range.start();
        let trimmed = strip_line_terminators(&bytes[range]);
        if trimmed.len() < min_matched {
            continue;
        }
        if let Some(byte) = required {
            // Keep the position just past the next occurrence across line boundaries.
            if next <= start {
                let Some(pos) = memchr::memchr2(byte, byte.to_ascii_uppercase(), &bytes[start..])
                else {
                    break;
                };
                next = start + pos + 1;
            }
            if next > start + trimmed.len() {
                continue;
            }
        }
        let line = match text {
            Some(text) => &text[start..start + trimmed.len()],
            None => match std::str::from_utf8(trimmed) {
                Ok(line) => line,
                Err(_) => continue,
            },
        };
        lines.push(Line {
            text: line,
            offset: start as u64,
            number,
        });
    }
    lines
}

#[test]
fn byte_filter_counts_distinct_keys_in_either_case() {
    let keys = b"abc4e9";
    for typos in 0..=keys.len() + 1 {
        let accepts = byte_filter("AaBc4Ee9", typos);
        for mask in 0..1 << keys.len() {
            let mut text = Vec::new();
            for (i, &byte) in keys.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    text.push(byte);
                }
            }
            let expected = keys.len() - text.len() <= typos;
            assert_eq!(accepts(&text), expected);
            text.make_ascii_uppercase();
            assert_eq!(accepts(&text), expected);
        }
    }
}

#[test]
fn required_byte_counts_ascii_case_variants_together() {
    assert_eq!(required_byte("", 0), None);
    assert_eq!(required_byte("Z", 0), Some(b'z'));
    assert_eq!(required_byte("XyZ", 1), None);
    assert_eq!(required_byte("FaF", 1), Some(b'f'));
    assert_eq!(required_byte("abBAcd", 2), None);
    assert_eq!(required_byte("fooBarO", 2), Some(b'o'));
    assert_eq!(required_byte("a1b1c1", 2), Some(b'1'));
    assert_eq!(required_byte("KKKK", 2), None);
}

#[test]
fn line_filter_preserves_offsets_and_checks_both_edges() {
    let data = b"aa\nX\n\nabx\r\nnope\nx\xffx\nX---\n---X\nz\nXyz";
    let lines = file_lines(data, 3, Some(b'x'));
    let rows: Vec<_> = lines.iter().map(|l| (l.text, l.number, l.offset)).collect();
    assert_eq!(
        rows,
        [
            ("abx", 4, 6),
            ("X---", 7, 20),
            ("---X", 8, 25),
            ("Xyz", 10, 32)
        ]
    );
    assert!(file_lines(b"abc\nX\r\n", 3, Some(b'x')).is_empty());
    assert!(file_lines(b"abc\n", 1, Some(b'\n')).is_empty());
    assert!(file_lines(b"abc\r\n", 1, Some(b'\r')).is_empty());
    assert!(file_lines(data, 3, Some(b'!')).is_empty());
    assert_eq!(file_lines(b"xyz\nxy\nx", 3, None).len(), 1);
}
