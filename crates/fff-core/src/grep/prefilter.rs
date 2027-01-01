use super::types::GrepSearchOptions;
use crate::index::constraints::{ConstraintPlan, ConstraintsBuffers};
use crate::index::{BigramFilter, clear_lowest_set_bit};
use crate::types::FileItem;
use fff_query_parser::Constraint;
use std::cmp::Ordering;
use std::ops::Range;

pub(super) const FIRST_RANKED: usize = 512;

pub(super) struct RankedFiles<'a> {
    files: Vec<&'a FileItem>,
    ranked: usize,
    offset: usize,
}

fn rank(a: &&FileItem, b: &&FileItem) -> Ordering {
    b.total_frecency_score()
        .cmp(&a.total_frecency_score())
        .then_with(|| b.modified.cmp(&a.modified))
}

fn rank_with_ties(a: &&FileItem, b: &&FileItem) -> Ordering {
    // All references point into one input slice, whose order breaks ties.
    rank(a, b).then_with(|| std::ptr::from_ref(*a).cmp(&std::ptr::from_ref(*b)))
}

// Checkouts often give consecutive files the same score and modification time.
fn rank_runs(files: &mut Vec<&FileItem>) -> bool {
    const MAX_RUNS: usize = 64;
    let mut runs: Vec<_> = files
        .chunk_by(|a, b| rank(a, b).is_eq())
        .take(MAX_RUNS + 1)
        .collect();
    if runs.len() > MAX_RUNS {
        return false;
    }
    if !runs.is_sorted_by(|a, b| rank(&a[0], &b[0]).is_le()) {
        runs.sort_by(|a, b| rank(&a[0], &b[0]));
        *files = runs.concat();
    }
    true
}

impl<'a> RankedFiles<'a> {
    fn new(mut files: Vec<&'a FileItem>, options: &GrepSearchOptions) -> Self {
        let offset = options.file_offset.min(files.len());
        let prefix = offset.saturating_add(FIRST_RANKED);
        let ranked = if offset == files.len()
            || (files.len() >= FIRST_RANKED * 8 && rank_runs(&mut files))
        {
            files.len()
        } else if prefix <= files.len() / 8 && options.page_limit <= FIRST_RANKED {
            files.select_nth_unstable_by(prefix, rank_with_ties);
            files[..prefix].sort_unstable_by(rank_with_ties);
            prefix
        } else {
            files.sort_by(rank);
            files.len()
        };
        Self {
            files,
            ranked,
            offset,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.files.len() - self.offset
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn batch(&mut self, range: Range<usize>) -> &[&'a FileItem] {
        let range = self.offset + range.start..self.offset + range.end;
        if range.end > self.ranked {
            self.files[self.ranked..].sort_unstable_by(rank_with_ties);
            self.ranked = self.files.len();
        }
        &self.files[range]
    }
}

/// Prefilter with a FilePath-constraint fallback: when constraints yield 0
/// files and the query had FilePath constraints, retry without them (the path
/// token was likely part of the search text).
#[allow(clippy::too_many_arguments)]
pub(super) fn prefilter_with_filepath_retry<'a>(
    files: &'a [FileItem],
    constraints: &[Constraint<'_>],
    bigram_candidates: Option<&[u64]>,
    base_count: usize,
    options: &GrepSearchOptions,
    arenas: crate::index::layers::LayerViews,
) -> (RankedFiles<'a>, usize) {
    let (files_to_search, filtered_file_count) = prefilter_files(
        files,
        constraints,
        bigram_candidates,
        base_count,
        options,
        arenas,
    );

    if !files_to_search.is_empty()
        || options.mode == super::GrepMode::Regex
        || options.classify_definitions == super::DefinitionMode::DefinitionOnly
    {
        return (files_to_search, filtered_file_count);
    }

    let Some(stripped) = strip_file_path_constraint_if_present(constraints) else {
        return (files_to_search, filtered_file_count);
    };

    prefilter_files(
        files,
        &stripped,
        bigram_candidates,
        base_count,
        options,
        arenas,
    )
}

/// Single pass prefilter that doesn't involve file reading
/// allocates only amount of memory required for storing references of the FileItems have to be
/// opened for grepping unaviodably, in the worst case allocates N * <word> memory if no prefilter needed
pub(super) fn prefilter_files<'a>(
    files: &'a [FileItem],
    constraints: &[Constraint<'_>],
    bigram_candidates: Option<&[u64]>,
    base_count: usize,
    options: &GrepSearchOptions,
    arenas: crate::index::layers::LayerViews,
) -> (RankedFiles<'a>, usize) {
    let max_file_size = options.max_file_size;
    let definition_only = options.classify_definitions == super::DefinitionMode::DefinitionOnly;
    let candidate_count = bigram_candidates.map(BigramFilter::count_candidates);
    let plan = if constraints.is_empty() {
        None
    } else {
        // Sparse content candidates need only inline glob checks, not a full-index path pass.
        let sparse = candidate_count.is_some_and(|count| count < files.len() / 2);
        Some(ConstraintPlan::build_with_prefilter(
            constraints,
            files,
            arenas,
            sparse,
        ))
    };

    let mut scratch = ConstraintsBuffers::default();

    let candidates = bigram_candidates.unwrap_or_default();
    let boundary = base_count
        .min(files.len())
        .min(candidates.len().saturating_mul(64));
    let (indexed, tail) = files.split_at(boundary);
    let mut prefiltered = Vec::with_capacity(candidate_count.map_or(0, |n| n + tail.len()));
    let mut consider = |idx, file: &'a FileItem| {
        if !file.is_deleted()
            && !file.is_binary()
            && (file.size_needs_stat() || (file.size > 0 && file.size <= max_file_size))
            && (!definition_only || file.supports_definitions())
            && plan
                .as_ref()
                .is_none_or(|p| p.matches(file, idx, arenas, &mut scratch))
        {
            prefiltered.push(file);
        }
    };

    for (word, (chunk, &mask)) in indexed.chunks(64).zip(candidates).enumerate() {
        let mut bits = mask;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            // Padding in the last word must never select an overlay file.
            let Some(file) = chunk.get(bit) else { break };
            consider(word * 64 + bit, file);
            bits = clear_lowest_set_bit(bits);
        }
    }
    for (offset, file) in tail.iter().enumerate() {
        consider(boundary + offset, file);
    }

    let total_count = prefiltered.len();

    (RankedFiles::new(prefiltered, options), total_count)
}

fn strip_file_path_constraint_if_present<'a>(
    constraints: &[Constraint<'a>],
) -> Option<fff_query_parser::ConstraintVec<'a>> {
    if !constraints
        .iter()
        .any(|c| matches!(c, Constraint::FilePath(_)))
    {
        return None;
    }

    let filtered: fff_query_parser::ConstraintVec<'a> = constraints
        .iter()
        .filter(|c| !matches!(c, Constraint::FilePath(_)))
        .cloned()
        .collect();

    Some(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::DefinitionMode;
    use crate::simd_path::ArenaView;

    #[test]
    fn equal_rank_runs_keep_the_input_order_across_pages() {
        for count in [1, 2, 17, 63, 64, 65, 131] {
            let files: Vec<_> = (0..count * 201)
                .map(|i| {
                    let run = i / 201;
                    let mut file = FileItem::new_raw(0, 1, (run % 5) as u64, None, false);
                    file.access_frecency_score = (run % 3) as i16;
                    file
                })
                .collect();
            let candidates: Vec<_> = files.iter().collect();
            let mut groups = candidates.clone();
            assert_eq!(rank_runs(&mut groups), count <= 64);
            if count > 64 {
                assert!(groups.iter().zip(&files).all(|(a, b)| std::ptr::eq(*a, b)));
            }
            check_pages(candidates);
        }
    }

    #[test]
    fn partial_ranking_matches_stable_sort_across_batch_boundaries() {
        let files: Vec<_> = (0..100_000)
            .map(|i| {
                let mut file = FileItem::new_raw(0, 1, (i * 17 % 31) as u64, None, false);
                file.access_frecency_score = (i * 13 % 7) as i16;
                file
            })
            .collect();
        check_pages(files.iter().filter(|file| file.modified != 8).collect());
        let mut all = RankedFiles::new(files.iter().collect(), &GrepSearchOptions::default());
        assert!(
            all.batch(0..all.len())
                .is_sorted_by(|a, b| rank_with_ties(a, b).is_le())
        );
    }

    fn check_pages(candidates: Vec<&FileItem>) {
        let mut expected = candidates.clone();
        expected.sort_by(rank);
        for (offset, limit) in [
            (0, 50),
            (113, 23),
            (971, 50),
            (50_000, 50),
            (0, 10_000),
            (usize::MAX, 50),
        ] {
            let mut list = RankedFiles::new(
                candidates.clone(),
                &GrepSearchOptions {
                    file_offset: offset,
                    page_limit: limit,
                    ..Default::default()
                },
            );
            let expected = &expected[offset.min(expected.len())..];
            assert_eq!(list.len(), expected.len());
            let mut start = 0;
            for end in [1, FIRST_RANKED - 1, FIRST_RANKED + 3, list.len()] {
                let end = end.min(list.len());
                assert!(
                    list.batch(start..end)
                        .iter()
                        .zip(&expected[start..end])
                        .all(|(a, b)| std::ptr::eq(*a, *b))
                );
                start = end;
            }
        }
    }

    #[test]
    fn glob_masks_use_absolute_indices_across_words_and_overlay_files() {
        let mut paths = crate::simd_path::ChunkedPathStoreBuilder::new(72);
        let files: Vec<_> = (0..72)
            .map(|i| {
                let mut file = FileItem::new_raw(0, 1, 100 - i, None, false);
                let name = if i % 3 == 1 { "a.rs" } else { "b.md" };
                file.path = paths.add_file_immediate(name, 0);
                file
            })
            .collect();
        let arenas = crate::index::layers::LayerViews::uniform(paths.as_arena_ptr());
        for (mask, even_only) in [([u64::MAX; 2], false), ([0x5555_5555_5555_5555, 1], true)] {
            let (mut selected, count) = prefilter_files(
                &files,
                &[Constraint::Glob("*.rs")],
                Some(&mask),
                65,
                &GrepSearchOptions::default(),
                arenas,
            );
            let expected = (0..72).filter(|i| i % 3 == 1 && (*i >= 65 || !even_only || i % 2 == 0));
            assert!(
                selected
                    .batch(0..count)
                    .iter()
                    .map(|f| 100 - f.modified)
                    .eq(expected)
            );
        }
    }

    #[test]
    fn definition_only_prefilters_before_sorting_and_offsets() {
        let files: Vec<_> = (0..70)
            .map(|idx| {
                let size = match idx {
                    9 => 0,
                    12 => 101,
                    _ => 10,
                };
                let mut file = FileItem::new_raw(0, size, 1000 - idx, None, idx == 6);
                file.mark_definition_language(["file.rs", "file.txt", "file.py"][idx as usize % 3]);
                file.set_deleted(idx == 8);
                if idx >= 65 {
                    file.set_layer(crate::SESSION_LAYER);
                }
                file
            })
            .collect();
        let all = [u64::MAX, u64::MAX];
        let even = [0x5555_5555_5555_5555, 1];
        for candidates in [None, Some(all.as_slice()), Some(even.as_slice())] {
            for mode in [
                DefinitionMode::Off,
                DefinitionMode::Classify,
                DefinitionMode::DefinitionOnly,
                DefinitionMode::UsageOnly,
            ] {
                let expected: Vec<_> = (0..70)
                    .filter(|idx| ![6, 8, 9, 12].contains(idx))
                    .filter(|idx| mode != DefinitionMode::DefinitionOnly || idx % 3 != 1)
                    .filter(|idx| {
                        *idx >= 65
                            || candidates.is_none_or(|bits| bits[idx / 64] & (1 << (idx % 64)) != 0)
                    })
                    .map(|idx| 1000 - idx as u64)
                    .collect();
                for offset in [0, 2, expected.len(), expected.len() + 1] {
                    let options = GrepSearchOptions {
                        max_file_size: 100,
                        classify_definitions: mode,
                        file_offset: offset,
                        ..Default::default()
                    };
                    let (mut result, count) = prefilter_files(
                        &files,
                        &[],
                        candidates,
                        65,
                        &options,
                        crate::index::layers::LayerViews::uniform(ArenaView::null()),
                    );
                    assert_eq!(count, expected.len());
                    assert_eq!(
                        result
                            .batch(0..result.len())
                            .iter()
                            .map(|file| file.modified)
                            .collect::<Vec<_>>(),
                        expected[offset.min(expected.len())..],
                    );
                }
            }
        }
    }
}
