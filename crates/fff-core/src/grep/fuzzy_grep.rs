use super::grep::{FileSearch, GrepContext, perform_grep};
use super::sink::{strip_line_terminators, truncate_display_bytes};
use super::types::{GrepMatch, GrepResult, GrepSearchOptions};
use crate::match_offsets::char_indices_to_byte_offsets;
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
    let mut seen = [false; 256];
    let mut variants = Vec::new();
    let mut unique = 0usize;
    for byte in grep_text.bytes() {
        let lower = byte.to_ascii_lowercase();
        if !seen[lower as usize] {
            seen[lower as usize] = true;
            unique += 1;
            variants.push(lower);
            if lower.is_ascii_lowercase() {
                variants.push(lower.to_ascii_uppercase());
            }
        }
    }
    let required = unique.saturating_sub(max_typos);
    let variants = variants.as_slice();

    perform_grep(
        files_to_search,
        options,
        ctx,
        filtered_file_count,
        FileSearch::Fuzzy,
        move |file, bytes| {
            if required > 0
                && variants
                    .iter()
                    .filter(|&&byte| memchr::memchr(byte, bytes).is_some())
                    .take(required)
                    .count()
                    < required
            {
                return Vec::new();
            }

            let lines = file_lines(bytes);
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
                indices.sort_unstable();
                // Delimiter-heavy identifiers need more room when every query character matched.
                let span = (indices[indices.len() - 1] - indices[0]) as usize + 1;
                let min_density = if indices.len() >= len { 45 } else { 65 };
                if span > len * 3
                    || indices.len() * 100 / span < min_density
                    || indices.windows(2).filter(|w| w[1] != w[0] + 1).count() > max_gaps
                {
                    continue;
                }
                let match_byte_offsets = char_indices_to_byte_offsets(display, indices);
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

fn file_lines(bytes: &[u8]) -> Vec<Line<'_>> {
    let mut lines = Vec::with_capacity((bytes.len() / 40).max(64));
    // Validate once for normal text. A malformed line should not hide other lines.
    let text = std::str::from_utf8(bytes).ok();
    let mut stepper = LineStep::new(b'\n', 0, bytes.len());
    let mut number = 0;
    while let Some(range) = stepper.next_match(bytes) {
        number += 1;
        let start = range.start();
        let trimmed = strip_line_terminators(&bytes[range]);
        if trimmed.is_empty() {
            continue;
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
