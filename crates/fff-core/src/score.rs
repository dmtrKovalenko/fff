use crate::{
    git::is_modified_status,
    index::constraints::apply_constraints,
    index::layers::{LayerId, LayerViews},
    match_offsets::byte_ranges,
    parallelism::SEARCH_THREAD_POOL,
    path_utils::DirectoryDistance,
    simd_path::{ArenaView, ChunkedString},
    types::{DirItem, FileItem, Score, ScoringContext},
};
use fff_query_parser::{Constraint, FFFQuery, FuzzyQuery};
use neo_frizbee::Scoring;
use rayon::prelude::*;
use smallvec::SmallVec;
use std::{
    path::MAIN_SEPARATOR,
    sync::atomic::{AtomicUsize, Ordering},
};

enum FileItems<'a> {
    All(&'a [FileItem]),
    Filtered(Vec<&'a FileItem>),
}

impl<'a> FileItems<'a> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            FileItems::All(s) => s.len(),
            FileItems::Filtered(v) => v.len(),
        }
    }

    #[inline]
    fn index(&self, index: usize) -> &'a FileItem {
        match self {
            FileItems::All(s) => &s[index],
            FileItems::Filtered(v) => v[index],
        }
    }
}

fn valid_parts<'a>(parts: &[&'a str]) -> SmallVec<[&'a str; 4]> {
    parts.iter().copied().filter(|p| p.len() >= 2).collect()
}

fn match_config(parts: &[&str], max_typos: u16) -> neo_frizbee::Config {
    let has_uppercase = parts
        .iter()
        .any(|part| part.chars().any(char::is_uppercase));
    neo_frizbee::Config {
        max_typos: Some(max_typos),
        sort: neo_frizbee::SortStrategy::Unsorted,
        scoring: Scoring {
            capitalization_bonus: if has_uppercase { 8 } else { 0 },
            matching_case_bonus: if has_uppercase { 4 } else { 0 },
            ..Default::default()
        },
        ..Default::default()
    }
}

fn needle_len(needle: &str) -> u16 {
    // Match columns are u16. Keep the filename bonus denominator nonzero.
    needle.len().clamp(1, u16::MAX as usize) as u16
}

fn part_config(mut options: neo_frizbee::Config, index: usize, part: &str) -> neo_frizbee::Config {
    if index > 0 {
        options.max_typos = options.max_typos.map(|n| n.min(needle_len(part)));
    }
    options
}

pub(crate) struct FileQuery<'q> {
    context: &'q ScoringContext<'q>,
    matcher: PathMatcher,
}

impl<'q> FileQuery<'q> {
    pub(crate) fn new(context: &'q ScoringContext<'q>) -> Self {
        let parts = fuzzy_parts(context.query).unwrap_or_default();
        Self {
            context,
            matcher: PathMatcher::files(parts, &match_config(parts, context.max_typos)),
        }
    }

    #[tracing::instrument(skip_all, level = tracing::Level::DEBUG)]
    pub(crate) fn search<'a>(
        &mut self,
        files: &'a [FileItem],
        base_count: usize,
        arenas: LayerViews,
        overlay_ranges: &[(usize, usize, LayerId, ArenaView)],
    ) -> (Vec<&'a FileItem>, Vec<Score>, usize) {
        let context = self.context;
        let base_end = base_count.min(files.len());
        let slices = overlay_ranges
            .iter()
            .rev()
            .map(|&(start, end, _, arena)| (&files[start..end], arena))
            .chain(std::iter::once((&files[..base_end], arenas.base())));

        let Some(parts) = fuzzy_parts(context.query) else {
            return rank_by_frecency(slices, context, arenas);
        };

        let mut results = Vec::new();
        let mut total_matched = 0;
        for (slice, arena) in slices {
            let (matches, count) = if context.current_file.is_some() {
                match_and_score_in_arena::<true>(slice, context, arena, parts, &mut self.matcher)
            } else {
                match_and_score_in_arena::<false>(slice, context, arena, parts, &mut self.matcher)
            };
            if results.is_empty() {
                results = matches;
            } else {
                results.extend(matches);
            }
            total_matched += count;
        }

        let (items, scores, _) = sort_and_paginate(results, context, |score| score.total);
        (items, scores, total_matched)
    }

    pub(crate) fn highlights(
        mut self,
        items: &[&FileItem],
        arenas: LayerViews,
    ) -> Vec<SmallVec<[(u32, u32); 4]>> {
        let parts = fuzzy_parts(self.context.query).unwrap_or_default();
        if parts
            .iter()
            .any(|part| matches!(part.as_bytes(), [b'A'..=b'Z']))
        {
            // One-letter terms affect scoring capitalization but never highlighting.
            let valid = valid_parts(parts);
            self.matcher =
                PathMatcher::new(&valid, 0, &match_config(&valid, self.context.max_typos));
        }
        self.matcher.highlights(items, arenas)
    }
}

// Ranks on a 16-byte (file, total) pair and builds the full Score only for the page.
fn rank_by_frecency<'a, 'arena>(
    slices: impl Iterator<Item = (&'a [FileItem], ArenaView<'arena>)>,
    context: &ScoringContext,
    arenas: LayerViews,
) -> (Vec<&'a FileItem>, Vec<Score>, usize) {
    let keep = context
        .pagination
        .offset
        .saturating_add(context.pagination.limit);
    let mut total_matched = 0;
    let mut totals: Vec<(&FileItem, i32)> = Vec::new();
    for (files, arena) in slices {
        if files.is_empty() {
            continue;
        }
        if context.query.constraints.is_empty()
            && context.pagination.limit > 0
            // Repeated selection pays off only when the page is small relative to the index.
            && files.len() >= 2 * SCORING_CHUNK_SIZE
            && keep <= (files.len() / 64).min(SCORING_CHUNK_SIZE / 8)
        {
            let chunk_top = |chunk: &'a [FileItem]| {
                let mut count = 0;
                let scores = chunk.iter().filter(|f| !f.is_deleted()).map(|file| {
                    count += 1;
                    (file, frecency_score(file, context, arena).total)
                });
                let best = best_in_chunk(scores, keep, |&total| total);
                (count, best)
            };
            // Keep one shortlist per worker. Smaller indexes can select the page in one pass.
            let chunks: Vec<_> = if context.max_threads > 1 && files.len() >= 65_536 {
                let workers = context.max_threads.min(rayon::current_num_threads());
                files
                    .par_chunks(files.len().div_ceil(workers).max(SCORING_CHUNK_SIZE))
                    .map(chunk_top)
                    .collect()
            } else {
                vec![chunk_top(files)]
            };
            for (count, best) in chunks {
                total_matched += count;
                totals.extend(best);
            }
        } else {
            let previous = totals.len();
            frecency_totals(files, context, arena, &mut totals);
            total_matched += totals.len() - previous;
        }
    }

    let page = ranked_page(totals, context, |a, b| {
        compare_file_scores(a.0, a.1, b.0, b.1)
    });
    let (items, scores) = page
        .map(|(file, _)| {
            (
                file,
                frecency_score(file, context, arenas.get(file.layer_id())),
            )
        })
        .unzip();
    (items, scores, total_matched)
}

fn fuzzy_parts<'q>(query: &'q FFFQuery<'q>) -> Option<&'q [&'q str]> {
    match &query.fuzzy_query {
        FuzzyQuery::Text(t) if t.len() >= 2 => Some(std::slice::from_ref(t)),
        FuzzyQuery::Parts(parts) if !parts.is_empty() => Some(parts.as_slice()),
        _ => None,
    }
}

/// Match + score directories against a fuzzy query.
/// Scoring: base_score, frecency_boost, distance_penalty, dirname_bonus.
#[tracing::instrument(skip_all, level = tracing::Level::DEBUG)]
pub(crate) fn fuzzy_match_and_score_dirs<'a>(
    dirs: &'a [DirItem],
    context: &ScoringContext,
    arenas: LayerViews,
) -> (Vec<&'a DirItem>, Vec<Score>, usize) {
    if dirs.is_empty() {
        return (vec![], vec![], 0);
    }

    let parsed_query = context.query;
    // Ghost dirs have no live files.
    let working_dirs = match apply_constraints(dirs, &parsed_query.constraints, arenas) {
        Some(mut filtered) => {
            filtered.retain(|dir| !dir.is_deleted());
            filtered
        }
        None => dirs.iter().filter(|dir| !dir.is_deleted()).collect(),
    };
    if working_dirs.is_empty() {
        return (vec![], vec![], 0);
    }

    let parts = valid_parts(fuzzy_parts(parsed_query).unwrap_or_default());
    let Some(main) = parts.first() else {
        return score_dirs_by_frecency(&working_dirs, context);
    };

    let path_matches = PathMatcher::new(&parts, 0, &match_config(&parts, context.max_typos))
        .matches(
            working_dirs.len(),
            |index| {
                let dir = working_dirs[index as usize];
                Some((&dir.path, arenas.get(dir.layer_id())))
            },
            context.max_threads,
        );

    let main_needle = main.as_bytes();
    let main_needle_len = needle_len(main);

    let mut dir_buf = String::with_capacity(64);
    let mut dirname_buf = String::with_capacity(32);
    let distance = context.current_file.map(DirectoryDistance::new);

    let results: Vec<(&DirItem, Score)> = path_matches
        .into_iter()
        .flatten()
        .map(|path_match| {
            let dir = working_dirs[path_match.index as usize];
            let dir_arena = arenas.get(dir.layer_id());
            let base_score = path_match.score as i32;
            let frecency_boost = base_score.saturating_mul(dir.max_access_frecency()) / 100;

            // Distance penalty from current file's directory.
            let distance_penalty = if let Some(distance) = &distance {
                dir.path.write_to_string(dir_arena, &mut dir_buf);
                distance.penalty(&dir_buf)
            } else {
                0
            };

            // Dirname bonus: if the match is in the last path segment.
            let last_seg_offset = dir.last_segment_offset();
            let match_start_approx = path_match.end_col.saturating_sub(main_needle_len - 1);
            let is_dirname_match = match_start_approx >= last_seg_offset;

            dir.write_dir_name_in(dir_arena, &mut dirname_buf);
            let dirname_len = dirname_buf.len();
            let is_exact_dirname = is_dirname_match
                && main_needle_len as usize == dirname_len
                && main_needle.eq_ignore_ascii_case(dirname_buf.as_bytes());

            let filename_bonus = if is_exact_dirname {
                base_score / 5 * 2 // 40% bonus for exact dirname match
            } else if is_dirname_match {
                base_score / 6 // ~16% bonus for fuzzy dirname match
            } else {
                0
            };

            let total = base_score
                .saturating_add(frecency_boost)
                .saturating_add(distance_penalty)
                .saturating_add(filename_bonus);

            let score = Score {
                total,
                base_score,
                filename_bonus,
                special_filename_bonus: 0,
                frecency_boost,
                git_status_boost: 0,
                git_recency_boost: 0,
                distance_penalty,
                current_file_penalty: 0,
                combo_match_boost: 0,
                path_alignment_bonus: 0,
                exact_match: is_exact_dirname || path_match.exact,
                match_type: if is_exact_dirname {
                    "exact_dirname"
                } else if is_dirname_match {
                    "fuzzy_dirname"
                } else if path_match.exact {
                    "exact_path"
                } else {
                    "fuzzy_path"
                },
            };

            (dir, score)
        })
        .collect();

    sort_and_paginate_dirs(results, context)
}

fn score_dirs_by_frecency<'a>(
    dirs: &[&'a DirItem],
    context: &ScoringContext,
) -> (Vec<&'a DirItem>, Vec<Score>, usize) {
    let results: Vec<(&DirItem, Score)> = dirs
        .iter()
        .map(|&dir| {
            let total = dir.max_access_frecency();
            let score = Score {
                total,
                frecency_boost: total,
                match_type: "frecency",
                ..Default::default()
            };

            (dir, score)
        })
        .collect();

    sort_and_paginate_dirs(results, context)
}

fn sort_and_paginate_dirs<'a>(
    results: Vec<(&'a DirItem, Score)>,
    context: &ScoringContext,
) -> (Vec<&'a DirItem>, Vec<Score>, usize) {
    let count = results.len();
    let page = ranked_page(results, context, |a, b| {
        b.1.total
            .cmp(&a.1.total)
            .then_with(|| std::ptr::from_ref(a.0).cmp(&std::ptr::from_ref(b.0)))
    });
    let (items, scores) = page.unzip();
    (items, scores, count)
}

fn match_and_score_in_arena<'a, const WITH_CURRENT_FILE: bool>(
    files: &'a [FileItem],
    context: &ScoringContext,
    arena: ArenaView,
    fuzzy_parts: &[&str],
    matcher: &mut PathMatcher,
) -> (Vec<(&'a FileItem, Score)>, usize) {
    if files.is_empty() {
        return (vec![], 0);
    }

    let working_files = match apply_constraints(
        files,
        &context.query.constraints,
        LayerViews::uniform(arena),
    ) {
        Some(filtered) if filtered.is_empty() => return (vec![], 0),
        Some(filtered) => FileItems::Filtered(filtered),
        None => FileItems::All(files),
    };
    // Users type `/` regardless of platform. Checking the OS separator alone
    // would miss forward-slash queries on Windows.
    let query_contains_path_separator = fuzzy_parts
        .iter()
        .any(|p| p.contains('/') || p.contains(MAIN_SEPARATOR));

    let batches = matcher.match_files(&working_files, context.max_threads, arena);
    let total_matched: usize = batches.iter().map(Vec::len).sum();

    let main_needle = fuzzy_parts[0].as_bytes(); // safe
    let main_needle_len = needle_len(fuzzy_parts[0]);

    let check_filename = !query_contains_path_separator && total_matched <= 15_000;
    let distance = context
        .current_file
        .filter(|_| WITH_CURRENT_FILE)
        .map(DirectoryDistance::new);
    let combo_path = context
        .last_same_query_match
        .as_ref()
        .map(|entry| entry.file_path.to_string_lossy());

    let score_match =
        |bufs: &mut ScoreBuffers, path_match: &neo_frizbee::Match| -> (&'a FileItem, Score) {
            let ScoreBuffers {
                path_buf,
                last_dir_penalty,
                filename_matcher,
            } = bufs;
            let file_idx = path_match.index as usize;
            let file = working_files.index(file_idx);

            let base_score = path_match.score as i32;
            let frecency_boost = base_score.saturating_mul(file.total_frecency_score()) / 100;

            let git_status_boost = if file.git_status.is_some_and(is_modified_status) {
                base_score * 15 / 100
            } else {
                0
            };
            let git_recency_boost = file.git_recency_score as i32;

            let filename_start = file.path.filename_offset;
            let distance_penalty = if WITH_CURRENT_FILE && let Some(distance) = &distance {
                if let Some((parent, penalty)) = *last_dir_penalty
                    && parent == file.parent_dir_index
                    && parent != u32::MAX
                {
                    penalty
                } else {
                    let path = path_text(&file.path, arena, path_buf);
                    let penalty = distance.penalty(&path[..usize::from(filename_start)]);
                    *last_dir_penalty = Some((file.parent_dir_index, penalty));
                    penalty
                }
            } else {
                0
            };

            let match_start_approx = path_match.end_col.saturating_sub(main_needle_len - 1);

            let end_col_filename_match = match_start_approx >= filename_start;
            let fname_len = file.path.byte_len as usize - filename_start as usize;
            let check_exact = end_col_filename_match && main_needle.len() == fname_len;
            let check_fallback = !end_col_filename_match && check_filename;
            let check_special = !end_col_filename_match && (5..=11).contains(&fname_len);
            let filename = if check_exact || check_fallback || check_special {
                file.path.filename_bytes(arena, path_buf)
            } else {
                &[]
            };
            let simd_filename_match = if check_fallback {
                filename_matcher
                    .get_or_insert_with(|| {
                        neo_frizbee::Matcher::new(
                            fuzzy_parts[0],
                            &match_config(fuzzy_parts, context.max_typos),
                        )
                    })
                    .match_one(std::str::from_utf8(filename).expect("UTF-8 filename"), 0)
            } else {
                None
            };

            let is_filename_match = end_col_filename_match || simd_filename_match.is_some();
            let is_exact_filename = simd_filename_match.is_some_and(|m| m.exact)
                || (check_exact && main_needle.eq_ignore_ascii_case(filename));

            let mut has_special_filename_bonus = false;
            let filename_bonus = if is_exact_filename {
                base_score / 5 * 2 // 40% bonus for exact filename match
            } else if is_filename_match {
                // Scale the fallback bonus by the quality of the filename match.
                let max_bonus = (base_score / 6).min(30);
                if let Some(fm) = simd_filename_match {
                    let max_possible = main_needle_len as i32 * 16;
                    let quality = (fm.score as i32).min(max_possible);
                    max_bonus * quality / max_possible
                } else {
                    max_bonus
                }
            } else if check_special && is_special_entry_point_file(filename) {
                has_special_filename_bonus = true;
                base_score * 5 / 100
            } else {
                0
            };

            let current_file_penalty = if WITH_CURRENT_FILE {
                calculate_current_file_penalty(file, base_score / 4, context, arena)
            } else {
                0
            };
            let combo_match_boost = {
                let last_same_query_match = context.last_same_query_match.as_ref().filter(|_| {
                    combo_path
                        .as_ref()
                        .and_then(|path| {
                            path.len()
                                .checked_sub(file.relative_path_len())
                                .and_then(|start| path.get(start..))
                        })
                        .is_some_and(|suffix| file.relative_path_eq(arena, suffix))
                });

                match last_same_query_match {
                    Some(_) if context.min_combo_count == 0 => 1000,
                    Some(combo_match) if combo_match.open_count >= context.min_combo_count => {
                        combo_match.open_count as i32 * context.combo_boost_score_multiplier
                    }
                    Some(combo_match) => combo_match.open_count as i32 * 5,
                    _ => 0,
                }
            };

            let path_alignment_bonus = if query_contains_path_separator && main_needle.len() > 10 {
                let common_suffix = file
                    .path
                    .common_suffix_len_ignore_ascii_case(arena, main_needle);

                let needle_len = main_needle.len();
                if common_suffix > 10 && needle_len > 0 {
                    let coverage = common_suffix * 100 / needle_len;
                    if coverage >= 30 {
                        base_score * coverage as i32 / 100
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            };

            let total = base_score
                .saturating_add(frecency_boost)
                .saturating_add(git_status_boost)
                .saturating_add(git_recency_boost)
                .saturating_add(distance_penalty)
                .saturating_add(filename_bonus)
                .saturating_add(current_file_penalty)
                .saturating_add(combo_match_boost)
                .saturating_add(path_alignment_bonus);

            let score = Score {
                total,
                base_score,
                current_file_penalty,
                filename_bonus,
                special_filename_bonus: if has_special_filename_bonus {
                    filename_bonus
                } else {
                    0
                },
                frecency_boost,
                git_status_boost,
                git_recency_boost,
                distance_penalty,
                combo_match_boost,
                path_alignment_bonus,
                exact_match: is_exact_filename || path_match.exact,
                match_type: if is_exact_filename {
                    "exact_filename"
                } else if is_filename_match {
                    "fuzzy_filename"
                } else if path_match.exact {
                    "exact_path"
                } else {
                    "fuzzy_path"
                },
            };

            (file, score)
        };

    let items_needed = if context.pagination.limit == 0 {
        usize::MAX
    } else {
        context
            .pagination
            .offset
            .saturating_add(context.pagination.limit)
    };
    let score_batch = |matches: &[neo_frizbee::Match]| {
        let mut bufs = ScoreBuffers::default();
        let scores = matches.iter().map(|m| score_match(&mut bufs, m));
        // Every global top-k result must belong to its worker's top-k.
        if total_matched >= SCORING_CHUNK_SIZE
            && items_needed <= SCORING_CHUNK_SIZE / 2
            && items_needed < matches.len()
        {
            best_in_chunk(scores, items_needed, |score| score.total)
        } else {
            scores.collect()
        }
    };
    let results = match batches.as_slice() {
        [batch] => score_batch(batch),
        _ if total_matched >= SCORING_CHUNK_SIZE => SEARCH_THREAD_POOL.install(|| {
            batches
                .par_iter()
                .flat_map_iter(|batch| score_batch(batch))
                .collect()
        }),
        _ => {
            let mut bufs = ScoreBuffers::default();
            let mut results = Vec::with_capacity(total_matched);
            results.extend(batches.iter().flatten().map(|m| score_match(&mut bufs, m)));
            results
        }
    };
    (results, total_matched)
}

const SCORING_CHUNK_SIZE: usize = 4096;

#[derive(Default)]
struct ScoreBuffers {
    path_buf: Vec<u8>,
    last_dir_penalty: Option<(u32, i32)>,
    filename_matcher: Option<neo_frizbee::Matcher>,
}

fn is_special_entry_point_file(filename: &[u8]) -> bool {
    matches!(
        filename,
        b"mod.rs"
            | b"lib.rs"
            | b"main.rs"
            | b"index.js"
            | b"index.jsx"
            | b"index.ts"
            | b"index.tsx"
            | b"index.mjs"
            | b"index.cjs"
            | b"index.vue"
            | b"__init__.py"
            | b"__main__.py"
            | b"main.go"
            | b"main.c"
            | b"index.php"
            | b"main.rb"
            | b"index.rb"
    )
}

#[inline]
fn frecency_score(file: &FileItem, context: &ScoringContext, arena: ArenaView) -> Score {
    // The three stored scores are i16, so all weighted terms fit together in i32.
    let frecency_boost =
        i32::from(file.access_frecency_score) + 4 * i32::from(file.modification_frecency_score);

    // Give modified/dirty files a boost even in frecency-only mode
    let git_status_boost = if file.git_status.is_some_and(is_modified_status) {
        frecency_boost * 15 / 100
    } else {
        0
    };
    let git_recency_boost = file.git_recency_score as i32;
    let current_file_penalty = calculate_current_file_penalty(file, frecency_boost, context, arena);
    let total = frecency_boost + git_status_boost + git_recency_boost + current_file_penalty;

    Score {
        total,
        base_score: 0,
        filename_bonus: 0,
        distance_penalty: 0,
        special_filename_bonus: 0,
        combo_match_boost: 0,
        path_alignment_bonus: 0,
        current_file_penalty,
        frecency_boost,
        git_status_boost,
        git_recency_boost,
        exact_match: false,
        match_type: "frecency",
    }
}

fn frecency_totals<'a>(
    files: &'a [FileItem],
    context: &ScoringContext,
    arena: ArenaView,
    out: &mut Vec<(&'a FileItem, i32)>,
) {
    let score = |file: &'a FileItem| {
        (!file.is_deleted()).then(|| (file, frecency_score(file, context, arena).total))
    };
    let constraints = &context.query.constraints;
    if let [Constraint::Extension(ext)] = &constraints[..] {
        out.extend(
            files
                .iter()
                .filter(|f| f.path.has_extension(arena, ext))
                .filter_map(score),
        );
    } else if let Some(selected) = apply_constraints(files, constraints, LayerViews::uniform(arena))
    {
        out.reserve(selected.len());
        out.extend(selected.into_iter().filter_map(score));
    } else {
        out.reserve(files.len());
        out.extend(files.iter().filter_map(score));
    }
}

#[inline]
fn calculate_current_file_penalty(
    file: &FileItem,
    base_score: i32,
    context: &ScoringContext,
    arena: ArenaView,
) -> i32 {
    if context
        .current_file
        .is_some_and(|current| base_score != 0 && file.relative_path_eq(arena, current))
    {
        -base_score
    } else {
        0
    }
}

#[tracing::instrument(skip_all, level = tracing::Level::DEBUG)]
fn sort_and_paginate<'a, S>(
    results: Vec<(&'a FileItem, S)>,
    context: &ScoringContext,
    total: impl Fn(&S) -> i32,
) -> (Vec<&'a FileItem>, Vec<S>, usize) {
    let count = results.len();
    let page = ranked_page(results, context, |a, b| {
        compare_file_scores(a.0, total(&a.1), b.0, total(&b.1))
    });
    let (items, scores) = page.unzip();
    (items, scores, count)
}

fn ranked_page<T, S>(
    mut results: Vec<(T, S)>,
    context: &ScoringContext,
    compare: impl Fn(&(T, S), &(T, S)) -> std::cmp::Ordering,
) -> impl Iterator<Item = (T, S)> {
    let count = results.len();
    let crate::PaginationArgs { offset, limit } = context.pagination;
    let offset = offset.min(count);
    let end = if limit == 0 {
        count
    } else {
        offset.saturating_add(limit).min(count)
    };
    // Both comparators break score ties by index order. Only sort the visible page.
    if end < count {
        results.select_nth_unstable_by(end, &compare);
        results.truncate(end);
    }
    if offset > 0 && offset < end {
        results.select_nth_unstable_by(offset, &compare);
    }
    results[offset..].sort_unstable_by(compare);
    results.into_iter().skip(offset)
}

type MatchBatches = SmallVec<[Vec<neo_frizbee::Match>; 1]>;

#[derive(Clone)]
struct PathMatcher {
    terms: SmallVec<[(usize, neo_frizbee::Matcher); 1]>,
    min_len: usize,
}

impl PathMatcher {
    fn files(parts: &[&str], config: &neo_frizbee::Config) -> Self {
        let parts = valid_parts(parts);
        // With two file terms, try the longer one first to reject more paths early.
        let reverse = parts.len() == 2 && parts[1].len() > parts[0].len();
        Self::new(&parts, usize::from(reverse), config)
    }

    fn new(parts: &[&str], first: usize, config: &neo_frizbee::Config) -> Self {
        debug_assert!(matches!(config.sort, neo_frizbee::SortStrategy::Unsorted));
        let min_len = config.max_typos.map_or(0, |typos| {
            parts
                .iter()
                .map(|s| s.chars().count())
                .max()
                .unwrap_or(0)
                .saturating_sub(typos as usize)
        });
        let mut terms = SmallVec::new();
        if min_len <= u16::MAX as usize && !parts.is_empty() {
            for (i, &part) in parts.iter().enumerate() {
                terms.push((
                    i,
                    neo_frizbee::Matcher::new(part, &part_config(*config, i, part)),
                ));
            }
            terms.swap(0, first);
        }
        Self { terms, min_len }
    }

    fn match_files(
        &mut self,
        files: &FileItems<'_>,
        max_threads: usize,
        arena: ArenaView,
    ) -> MatchBatches {
        self.matches(
            files.len(),
            |i| {
                let file = files.index(i as usize);
                (!file.is_deleted()).then_some((&file.path, arena))
            },
            max_threads,
        )
    }

    fn matches<'p>(
        &mut self,
        len: usize,
        resolve: impl Fn(u32) -> Option<(&'p ChunkedString, ArenaView<'p>)> + Sync,
        max_threads: usize,
    ) -> MatchBatches {
        assert!(
            len <= u32::MAX as usize,
            "too many paths for fuzzy matching"
        );
        if self.terms.is_empty() || len == 0 {
            return MatchBatches::new();
        }
        let parallel = len > 2000 && max_threads != 1;
        let workers = if parallel {
            let n = SEARCH_THREAD_POOL
                .current_num_threads()
                .min(len.div_ceil(2000));
            if max_threads == 0 {
                n
            } else {
                n.min(max_threads)
            }
        } else {
            1
        };
        const MAX_CHUNK: usize = 1024;
        let chunk_size = len.div_ceil(workers * 16).clamp(256, MAX_CHUNK);
        let chunks = len.div_ceil(chunk_size);
        let next = AtomicUsize::new(0);
        let run = |matcher: &mut Self| {
            let mut matches = Vec::with_capacity(len.div_ceil(workers).min(8192));
            let mut bytes = SmallVec::from_buf([0u8; 16 * 1024]);
            let mut paths = [(0, 0); MAX_CHUNK];
            loop {
                let chunk = next.fetch_add(1, Ordering::Relaxed);
                if chunk >= chunks {
                    return matches;
                }
                let start = chunk * chunk_size;
                let end = start.saturating_add(chunk_size).min(len);
                let (mut used, mut count) = (0, 0);
                for index in start as u32..end as u32 {
                    let Some((path, arena)) = resolve(index) else {
                        continue;
                    };
                    let n = usize::from(path.byte_len);
                    if n < matcher.min_len {
                        continue;
                    }
                    if used + n > bytes.len() {
                        matcher.match_batch(&bytes[..used], &paths[..count], &mut matches);
                        (used, count) = (0, 0);
                        if n > bytes.len() {
                            bytes.resize(n, 0);
                        }
                    }
                    path.read_bytes(arena, &mut bytes[used..]);
                    paths[count] = (index, path.byte_len);
                    used += n;
                    count += 1;
                }
                matcher.match_batch(&bytes[..used], &paths[..count], &mut matches);
            }
        };
        if !parallel {
            return smallvec::smallvec![run(self)];
        }
        SEARCH_THREAD_POOL.install(|| {
            let batches = (0..workers)
                .into_par_iter()
                .map(|_| run(&mut self.clone()))
                .collect();
            MatchBatches::from_vec(batches)
        })
    }

    fn match_batch(
        &mut self,
        bytes: &[u8],
        paths: &[(u32, u16)],
        matches: &mut Vec<neo_frizbee::Match>,
    ) {
        // Validate many UTF-8 paths in one pass, then split at their original byte lengths.
        let mut names = std::str::from_utf8(bytes).expect("UTF-8 paths");
        for &(index, len) in paths {
            let (name, rest) = names.split_at(usize::from(len));
            names = rest;
            if let Some(hit) = self.match_path(name, index) {
                matches.push(hit);
            }
        }
    }

    #[inline]
    fn match_path(&mut self, name: &str, index: u32) -> Option<neo_frizbee::Match> {
        let count = self.terms.len();
        let ((_, first), rest) = self.terms.split_first_mut()?;
        let mut hit = first.match_one(name, index)?;
        for (i, matcher) in rest {
            let next = matcher.match_one(name, index)?;
            hit.score = ((usize::from(hit.score) + usize::from(next.score)) / count) as u16;
            hit.exact &= next.exact;
            if *i == 0 {
                hit.end_col = next.end_col;
            }
        }
        Some(hit)
    }

    fn highlights(
        &mut self,
        items: &[&FileItem],
        arenas: LayerViews,
    ) -> Vec<SmallVec<[(u32, u32); 4]>> {
        if self.terms.is_empty() || items.is_empty() {
            return vec![SmallVec::new(); items.len()];
        }

        let mut bytes = Vec::new();
        let mut marked = Vec::new();
        items
            .iter()
            .map(|item| {
                let path = path_text(&item.path, arenas.get(item.layer_id()), &mut bytes);
                if let [(_, matcher)] = self.terms.as_mut_slice() {
                    let Some(hit) = matcher.match_one_indices(path, 0) else {
                        return SmallVec::new();
                    };
                    // neo_frizbee returns the matched bytes in reverse order.
                    return byte_ranges(path, hit.indices.into_iter().rev());
                }

                marked.clear();
                marked.resize(path.len(), false);
                let mut end = 0;
                for (_, matcher) in &mut self.terms {
                    let Some(hit) = matcher.match_one_indices(path, 0) else {
                        continue;
                    };
                    for index in hit.indices {
                        if let Some(mark) = marked.get_mut(index as usize) {
                            *mark = true;
                            end = end.max(index as usize + 1);
                        }
                    }
                }
                byte_ranges(
                    path,
                    marked[..end]
                        .iter()
                        .enumerate()
                        .filter_map(|(i, &hit)| hit.then_some(i as u32)),
                )
            })
            .collect()
    }
}

#[inline]
fn path_text<'a>(path: &ChunkedString, arena: ArenaView, bytes: &'a mut Vec<u8>) -> &'a str {
    let n = usize::from(path.byte_len);
    if n > bytes.len() {
        bytes.resize(n.next_power_of_two(), 0);
    }
    path.read_to_buf(arena, bytes)
}

fn best_in_chunk<'a, S>(
    scores: impl Iterator<Item = (&'a FileItem, S)>,
    keep: usize,
    total: impl Fn(&S) -> i32,
) -> Vec<(&'a FileItem, S)> {
    let mut best = Vec::with_capacity(2 * keep);
    let mut cutoff = None;
    let compare = |a: &(&FileItem, S), b: &(&FileItem, S)| {
        compare_file_scores(a.0, total(&a.1), b.0, total(&b.1))
    };
    for (file, score) in scores {
        if cutoff.is_some_and(|(other, worst)| {
            !compare_file_scores(file, total(&score), other, worst).is_lt()
        }) {
            continue;
        }
        best.push((file, score));
        if best.len() == 2 * keep {
            let (_, worst, _) = best.select_nth_unstable_by(keep - 1, compare);
            cutoff = Some((worst.0, total(&worst.1)));
            best.truncate(keep);
        }
    }
    if best.len() > keep {
        best.select_nth_unstable_by(keep - 1, compare);
        best.truncate(keep);
    }
    best
}

fn compare_file_scores(
    a: &FileItem,
    a_total: i32,
    b: &FileItem,
    b_total: i32,
) -> std::cmp::Ordering {
    b_total
        .cmp(&a_total)
        .then_with(|| b.modified.cmp(&a.modified))
        .then_with(|| std::ptr::from_ref(a).cmp(&std::ptr::from_ref(b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PaginationArgs;
    use fff_query_parser::QueryParser;

    #[test]
    fn long_queries_do_not_wrap_match_columns() {
        let query = "a".repeat(usize::from(u16::MAX) + 1);
        assert_eq!(needle_len(&query), u16::MAX);
        let opts = match_config(&[&query], 0);
        let hits =
            PathMatcher::new(&[&query], 0, &opts).matches(1, |_| panic!("no path is that long"), 1);
        assert!(hits.is_empty());
        let hits = PathMatcher::new(&["ok", &query], 0, &opts).matches(
            1,
            |_| panic!("no path is that long"),
            1,
        );
        assert!(hits.is_empty());
    }

    #[test]
    fn path_matching_keeps_long_names_and_unicode_across_chunk_boundaries() {
        let long = format!("{}needle.rs", "深い/".repeat(2500));
        let paths = ["not-this", "123456789012345é/needle.rs", long.as_str()];
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(paths.len());
        let names: Vec<_> = paths
            .iter()
            .map(|name| store.add_file_immediate(name, 0))
            .collect();
        let arena = store.as_arena_ptr();
        let opts = match_config(&["needle"], 0);
        let matches = PathMatcher::new(&["needle"], 0, &opts).matches(
            515,
            |index| {
                let i = match index {
                    0 | 256 => 2,
                    257 | 514 => 1,
                    _ => 0,
                };
                Some((&names[i], arena))
            },
            1,
        );
        assert_eq!(
            matches
                .iter()
                .flatten()
                .map(|hit| hit.index)
                .collect::<Vec<_>>(),
            [0, 256, 257, 514]
        );
    }

    #[test]
    fn fuzzy_ranges_use_the_search_pool_above_the_serial_cutoff() {
        let options = neo_frizbee::Config {
            sort: neo_frizbee::SortStrategy::Unsorted,
            ..Default::default()
        };
        let caller = std::thread::current().id();
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let path = store.add_file_immediate("src/lib.rs", 4);
        let arena = store.as_arena_ptr();
        for (len, threads, pooled) in [
            (2000, 4, false),
            (2001, 4, true),
            (32_768, 1, false),
            (32_768, 4, true),
        ] {
            let resolve = |index: u32| {
                if pooled {
                    assert!(SEARCH_THREAD_POOL.current_thread_index().is_some());
                } else {
                    assert_eq!(std::thread::current().id(), caller);
                }
                (!index.is_multiple_of(3)).then_some((&path, arena))
            };
            let mut indices: Vec<_> = PathMatcher::new(&["lib"], 0, &options)
                .matches(len, resolve, threads)
                .into_iter()
                .flatten()
                .map(|m| m.index)
                .collect();
            indices.sort_unstable();
            assert!(
                indices
                    .into_iter()
                    .eq((0..len as u32).filter(|i| !i.is_multiple_of(3)))
            );
        }
    }

    #[test]
    fn longer_second_part_preserves_matches_and_first_part_positions() {
        let paths: Vec<_> = [
            "src/controller.rs",
            "src/contrller.rs",
            "test/src.rs",
            "日本語/controller.tsx",
            "src/utils.rs",
            "src/controller/controller.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let mut files: Vec<_> = paths
            .iter()
            .map(|path| FileItem::new_raw(path.rfind('/').unwrap() as u16 + 1, 0, 0, None, false))
            .collect();
        let (store, strings) =
            crate::simd_path::build_chunked_path_store_from_strings(&paths, &files);
        for (file, path) in files.iter_mut().zip(strings) {
            file.set_path(path);
        }
        let arena = store.as_arena_ptr();
        let working = FileItems::All(&files);
        for parts in [
            ["src", "controller"],
            ["rs", "contrller"],
            ["rs", "日本語"],
            ["no", "absent"],
            ["src", "src/controller.rs"],
        ] {
            for max_typos in [0, 2, 4] {
                let options = neo_frizbee::Config {
                    max_typos: Some(max_typos),
                    sort: neo_frizbee::SortStrategy::Unsorted,
                    ..Default::default()
                };
                let first =
                    PathMatcher::files(&parts[..1], &options).match_files(&working, 1, arena);
                let mut second_options = options;
                second_options.max_typos = Some(max_typos.min(parts[1].len() as u16));
                let second = PathMatcher::files(&parts[1..], &second_options)
                    .match_files(&working, 1, arena);
                let mut expected: Vec<_> = first
                    .iter()
                    .flatten()
                    .filter_map(|a| {
                        let b = second.iter().flatten().find(|b| b.index == a.index)?;
                        Some((
                            a.index,
                            ((a.score as u32 + b.score as u32) / 2) as u16,
                            a.end_col,
                            a.exact && b.exact,
                        ))
                    })
                    .collect();
                let mut actual: Vec<_> = PathMatcher::files(&parts, &options)
                    .match_files(&working, 4, arena)
                    .iter()
                    .flatten()
                    .map(|m| (m.index, m.score, m.end_col, m.exact))
                    .collect();
                expected.sort_unstable();
                actual.sort_unstable();
                assert_eq!(actual, expected, "{parts:?}, typos={max_typos}");
            }
        }
    }

    #[test]
    fn multipart_matches_preserve_per_term_rounding_and_indices() {
        let paths = [
            "test/深い/src/café.rs",
            "src/testing.rs",
            "src/test/深い.rs",
            "src/深い.rs",
            "readme",
        ];
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(paths.len());
        let names: Vec<_> = paths
            .iter()
            .map(|name| store.add_file_immediate(name, 0))
            .collect();
        let arena = store.as_arena_ptr();
        let parts = ["src", "test", "深い"];
        for typos in [0, 1] {
            let opts = match_config(&parts, typos);
            let scores = paths.map(|path| {
                let [Some(a), Some(b), Some(c)] =
                    parts.map(|part| neo_frizbee::Matcher::new(part, &opts).match_one(path, 0))
                else {
                    return None;
                };
                let score =
                    ((u32::from(a.score) + u32::from(b.score)) / 3 + u32::from(c.score)) / 3;
                Some((score as u16, a.exact && b.exact && c.exact, a.end_col))
            });
            let count = 4101u32;
            let expected: Vec<_> = (0..count)
                .filter(|index| !index.is_multiple_of(7))
                .filter_map(|index| {
                    let (score, exact, end_col) = scores[index as usize % scores.len()]?;
                    Some((index, score, exact, end_col))
                })
                .collect();
            assert!(!expected.is_empty());
            for threads in [1, 4] {
                let mut actual: Vec<_> = PathMatcher::new(&parts, 0, &opts)
                    .matches(
                        count as usize,
                        |index| {
                            (!index.is_multiple_of(7))
                                .then_some((&names[index as usize % paths.len()], arena))
                        },
                        threads,
                    )
                    .into_iter()
                    .flatten()
                    .map(|m| (m.index, m.score, m.exact, m.end_col))
                    .collect();
                actual.sort_unstable();
                assert_eq!(actual, expected, "{typos} typos, {threads} threads");
            }
        }
    }

    #[test]
    fn fuzzy_parallel_and_sequential_scores_match() {
        let paths: Vec<_> = (0..36_000)
            .map(|index| {
                format!(
                    "src/components/group_{}/controller_é_{index}.tsx",
                    index / 100
                )
            })
            .collect();
        let mut files: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let mut file = FileItem::new_raw(
                    path.rfind('/').unwrap() as u16 + 1,
                    0,
                    index as u64,
                    Some(crate::git::Status::WT_MODIFIED),
                    false,
                );
                file.parent_dir_index = (index / 100) as u32;
                file.access_frecency_score = (index % 97) as i16;
                file.modification_frecency_score = (index % 29) as i16;
                file.git_recency_score = (index % 13) as i16;
                file.set_deleted(index % 97 == 0);
                file
            })
            .collect();
        let (store, strings) =
            crate::simd_path::build_chunked_path_store_from_strings(&paths, &files);
        for (file, path) in files.iter_mut().zip(strings) {
            file.set_path(path);
        }
        let arena = store.as_arena_ptr();
        let parser = QueryParser::default();
        for text in [
            "mo",
            "controller",
            "src controller",
            "group_0/controller_é_1.tsx",
            "*.tsx",
        ] {
            let query = parser.parse(text);
            for current_file in [None, Some(paths[1].as_str())] {
                let mut context = ScoringContext {
                    max_threads: 4,
                    current_file,
                    ..test_context(&query)
                };
                let search = |context: &ScoringContext| {
                    let (items, scores, count) = FileQuery::new(context).search(
                        &files,
                        files.len(),
                        LayerViews::uniform(arena),
                        &[],
                    );
                    (items.into_iter().zip(scores).collect::<Vec<_>>(), count)
                };
                let (mut parallel, parallel_total) = search(&context);
                context.max_threads = 1;
                let (mut sequential, sequential_total) = search(&context);
                parallel.sort_unstable_by_key(|(file, _)| file.modified);
                sequential.sort_unstable_by_key(|(file, _)| file.modified);
                assert_eq!(parallel_total, sequential_total);
                assert_eq!(parallel.len(), sequential.len(), "{text}");
                for ((a, a_score), (b, b_score)) in parallel.iter().zip(&sequential) {
                    assert!(std::ptr::eq(*a, *b));
                    assert_eq!(a_score, b_score, "{text}");
                }
                context.pagination = PaginationArgs {
                    offset: 37,
                    limit: 50,
                };
                let (sequential_items, sequential_scores, expected_count) =
                    sort_and_paginate(sequential, &context, |score| score.total);
                context.max_threads = 4;
                let (parallel_items, parallel_scores, count) = FileQuery::new(&context).search(
                    &files,
                    files.len() / 2,
                    LayerViews::uniform(arena),
                    &[(files.len() / 2, files.len(), 1, arena)],
                );
                assert_eq!(count, expected_count);
                assert_eq!(
                    parallel_items
                        .iter()
                        .map(|f| f.modified)
                        .collect::<Vec<_>>(),
                    sequential_items
                        .iter()
                        .map(|f| f.modified)
                        .collect::<Vec<_>>()
                );
                assert_eq!(parallel_scores, sequential_scores);
                if text != "controller" {
                    continue;
                }
                context.pagination = PaginationArgs {
                    offset: 0,
                    limit: 0,
                };
                let (all_items, all_scores, all_total) =
                    sort_and_paginate(parallel, &context, |score| score.total);
                assert_eq!(all_total, parallel_total);
                let cases = [
                    (0, 1, 1),
                    (0, 1, 4),
                    (49, 50, 1),
                    (49, 50, 4),
                    (SCORING_CHUNK_SIZE / 2 - 50, 50, 4),
                    (SCORING_CHUNK_SIZE + 1, 50, 4),
                    (16_000, 50, 1),
                    (0, usize::MAX, 4),
                    (usize::MAX, 50, 4),
                ];
                for (offset, limit, max_threads) in cases {
                    context.pagination = PaginationArgs { offset, limit };
                    context.max_threads = max_threads;
                    let start = offset.min(all_items.len());
                    let end = start.saturating_add(limit).min(all_items.len());
                    let expected_items = &all_items[start..end];
                    let expected_scores = &all_scores[start..end];
                    let (items, scores, total) = FileQuery::new(&context).search(
                        &files,
                        files.len() / 3,
                        LayerViews::uniform(arena),
                        &[(files.len() / 3, files.len(), 1, arena)],
                    );
                    assert_eq!(
                        total, parallel_total,
                        "{text}, offset={offset}, limit={limit}"
                    );
                    assert_eq!(items.len(), expected_items.len());
                    assert!(
                        items
                            .iter()
                            .zip(expected_items)
                            .all(|(a, b)| std::ptr::eq(*a, *b))
                    );
                    assert_eq!(scores, expected_scores);
                }
            }
        }
    }

    #[test]
    fn frecency_parallel_and_sequential_scores_match() {
        let mut files: Vec<_> = (0..132_000)
            .map(|index| {
                let mut file =
                    FileItem::new_raw(0, 0, index, Some(crate::git::Status::WT_MODIFIED), false);
                file.access_frecency_score = (index % 97) as i16;
                file.modification_frecency_score = (index % 29) as i16;
                file.git_recency_score = (index % 13) as i16;
                file.set_deleted(index % 7 == 0);
                file
            })
            .collect();
        for (file, score) in files[1..3].iter_mut().zip([i16::MAX, i16::MIN]) {
            file.access_frecency_score = score;
            file.modification_frecency_score = score;
            file.git_recency_score = score;
        }
        let parser = QueryParser::default();
        let query = parser.parse("");
        let mut context = ScoringContext {
            max_threads: 4,
            max_typos: 0,
            combo_boost_score_multiplier: 0,
            min_combo_count: 0,
            pagination: PaginationArgs {
                offset: 0,
                limit: 50,
            },
            ..test_context(&query)
        };
        for count in [0, 1, 1000, 40_000, 132_000] {
            let full = full_frecency_scores(&files[..count], &context, ArenaView::null());
            assert_eq!(full.len(), count - count.div_ceil(7));
            assert!(full.iter().all(|(file, _)| !file.is_deleted()));
            if count >= 3 {
                assert_eq!(full[0].1.total, 221_177);
                assert_eq!(full[1].1.total, -221_184);
            }
            let (expected_items, expected_scores, expected_total) =
                sort_and_paginate(full, &context, |score| score.total);
            for max_threads in [1, 4] {
                context.max_threads = max_threads;
                let (items, scores, total) = rank_by_frecency(
                    [
                        (&files[count / 2..count], ArenaView::null()),
                        (&files[..count / 2], ArenaView::null()),
                    ]
                    .into_iter(),
                    &context,
                    LayerViews::uniform(ArenaView::null()),
                );
                assert_eq!(total, expected_total);
                assert_eq!(items.len(), expected_items.len());
                for (a, b) in items.iter().zip(&expected_items) {
                    assert!(std::ptr::eq(*a, *b));
                }
                assert_eq!(scores, expected_scores);
            }
        }
    }

    fn full_frecency_scores<'a>(
        files: &'a [FileItem],
        context: &ScoringContext,
        arena: ArenaView,
    ) -> Vec<(&'a FileItem, Score)> {
        files
            .iter()
            .filter(|f| !f.is_deleted())
            .map(|file| (file, frecency_score(file, context, arena)))
            .collect()
    }

    #[test]
    fn matching_uses_all_terms_for_smart_case_and_preserves_input_order() {
        for (last, caps, case) in [("école", 0, 0), ("École", 8, 4)] {
            let config = match_config(&["file", last], 2);
            assert_eq!(config.max_typos, Some(2));
            assert_eq!(config.sort, neo_frizbee::SortStrategy::Unsorted);
            assert_eq!(config.scoring.capitalization_bonus, caps);
            assert_eq!(config.scoring.matching_case_bonus, case);
        }
    }

    #[test]
    fn directory_frecency_explains_the_returned_order() {
        let dirs = [3, 7].map(|score| {
            let dir = DirItem::new(crate::simd_path::ChunkedString::empty(), 0);
            dir.update_frecency_if_larger(score);
            dir
        });
        let parser = QueryParser::default();
        let query = parser.parse("");
        let (items, scores, count) =
            score_dirs_by_frecency(&[&dirs[0], &dirs[1]], &test_context(&query));
        assert_eq!(count, 2);
        assert_eq!(scores.len(), 2);
        assert!(std::ptr::eq(items[0], &dirs[1]));
        for (score, total) in scores.iter().zip([7, 3]) {
            assert_eq!(score.total, total);
            assert_eq!(score.frecency_boost, total);
            assert_eq!(score.match_type, "frecency");
        }
    }

    #[test]
    fn chunk_selection_bounds_work_even_on_improving_scores() {
        use std::cell::Cell;

        let file = FileItem::new_raw(0, 0, 0, None, false);
        let reads = Cell::new(0);
        let before_last = Cell::new(0);
        let scores = (0..4096)
            .map(|i| (&file, 2 * i))
            .chain(std::iter::once_with(|| {
                before_last.set(reads.get());
                // Just below the worst retained score, above every discarded score.
                (&file, 2 * (4096 - 128) - 1)
            }));
        let best = best_in_chunk(scores, 128, |&score| {
            reads.set(reads.get() + 1);
            score
        });
        assert_eq!(best.len(), 128);
        assert!(best.iter().all(|(_, score)| *score >= 2 * (4096 - 128)));
        // Reject the last score without reselecting the page. Avoid a selection per new hit.
        assert_eq!(reads.get(), before_last.get() + 1);
        assert!(reads.get() < 32 * 4096);
    }

    #[test]
    fn chunk_selection_keeps_ties_in_every_input_order() {
        let files = [4, 4, 0, 7, 4, 7].map(|time| FileItem::new_raw(0, 0, time, None, false));
        let scores = [10, 10, i32::MAX, 10, i32::MIN, 10];
        let ranked = [2, 3, 5, 0, 1, 4].map(|i| (&files[i], scores[i]));
        for mut permutation in 0..720 {
            let mut input = ranked;
            for n in 2..=input.len() {
                input.swap(n - 1, permutation % n);
                permutation /= n;
            }
            for keep in 1..=input.len() + 1 {
                let best = best_in_chunk(input.into_iter(), keep, |&s| s);
                assert_eq!(best.len(), keep.min(input.len()));
                for &(file, score) in ranked.iter().take(keep) {
                    assert!(
                        best.iter()
                            .any(|&(f, s)| std::ptr::eq(f, file) && s == score)
                    );
                }
            }
        }
    }

    #[test]
    fn frecency_fast_path_matches_full_sort() {
        let paths: Vec<_> = (0..140_000)
            .map(|index| format!("src/group_{}/file_{index}.rs", index / 100))
            .collect();
        let mut files: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let mut file = FileItem::new_raw(
                    path.rfind('/').unwrap() as u16 + 1,
                    0,
                    index as u64,
                    Some(crate::git::Status::WT_MODIFIED),
                    false,
                );
                file.access_frecency_score = (index % 97) as i16;
                file.modification_frecency_score = (index % 29) as i16;
                file.git_recency_score = (index % 13) as i16;
                // The last worker has fewer live files than a 50-item page.
                file.set_deleted(index % 11 == 0 || (index >= 110_000 && index % 1000 != 0));
                file
            })
            .collect();
        let (store, strings) =
            crate::simd_path::build_chunked_path_store_from_strings(&paths, &files);
        for (file, path) in files.iter_mut().zip(strings) {
            file.set_path(path);
        }
        let arena = store.as_arena_ptr();
        let parser = QueryParser::default();
        let query = parser.parse("");
        // Exercise both sequential and parallel top-k selection in one search.
        let base_count = files.len() / 4;
        let pages = [
            (0, 1),
            (30, 50),
            (78, 50),
            (127, 1),
            (1, 128),
            (100, 29),
            (0, 129),
            (12, 500),
            (13, 500),
        ];
        for current_file in [None, Some(paths[3].as_str())] {
            for (offset, limit) in pages {
                for max_threads in [1, 4] {
                    let context = ScoringContext {
                        max_threads,
                        max_typos: 0,
                        current_file,
                        combo_boost_score_multiplier: 0,
                        min_combo_count: 0,
                        pagination: PaginationArgs { offset, limit },
                        ..test_context(&query)
                    };
                    let mut full = Vec::new();
                    for slice in [&files[base_count..], &files[..base_count]] {
                        full.extend(full_frecency_scores(slice, &context, arena));
                    }
                    let (expected_items, expected_scores, expected_total) =
                        sort_and_paginate(full, &context, |score| score.total);
                    let (items, scores, total) = rank_by_frecency(
                        [(&files[base_count..], arena), (&files[..base_count], arena)].into_iter(),
                        &context,
                        LayerViews::uniform(arena),
                    );
                    let case = format!("{current_file:?}, {offset}+{limit}, threads={max_threads}");
                    assert_eq!(total, expected_total, "{case}");
                    assert_eq!(items.len(), expected_items.len(), "{case}");
                    assert!(
                        items
                            .iter()
                            .zip(&expected_items)
                            .all(|(a, b)| std::ptr::eq(*a, *b)),
                        "{case}"
                    );
                    assert_eq!(scores, expected_scores, "{case}");
                }
            }
        }
    }

    #[test]
    fn pagination_matches_full_ranking() {
        let files: Vec<_> = (0..257)
            .map(|i| FileItem::new_raw(0, 0, i as u64, None, false))
            .collect();
        let dirs: Vec<_> = (0..257)
            .map(|_| DirItem::new(crate::simd_path::ChunkedString::empty(), 0))
            .collect();
        let parser = QueryParser::default();
        let query = parser.parse("");
        for count in [0, 1, 3, 100, 101, 257] {
            let results: Vec<_> = files[..count]
                .iter()
                .enumerate()
                .map(|(index, file)| {
                    (
                        file,
                        Score {
                            total: (index * 73 % 257) as i32,
                            ..Default::default()
                        },
                    )
                })
                .collect();
            let mut expected = results.clone();
            expected.sort_by(|a, b| {
                b.1.total
                    .cmp(&a.1.total)
                    .then_with(|| b.0.modified.cmp(&a.0.modified))
            });
            for offset in [0, 1, count / 2, count, usize::MAX] {
                for limit in [0, 1, 2, 50, count, usize::MAX] {
                    let context = ScoringContext {
                        max_typos: 0,
                        combo_boost_score_multiplier: 0,
                        min_combo_count: 0,
                        pagination: PaginationArgs { offset, limit },
                        ..test_context(&query)
                    };
                    let expected_page: Vec<_> = expected
                        .iter()
                        .skip(offset)
                        .take(if limit == 0 { count } else { limit })
                        .map(|(_, score)| score.total)
                        .collect();
                    let (items, scores, total) =
                        sort_and_paginate(results.clone(), &context, |s| s.total);
                    assert_eq!(total, count);
                    assert_eq!(items.len(), expected_page.len());
                    assert_eq!(
                        scores.iter().map(|score| score.total).collect::<Vec<_>>(),
                        expected_page
                    );
                    let dir_results = results
                        .iter()
                        .enumerate()
                        .map(|(index, (_, score))| (&dirs[index], score.clone()))
                        .collect();
                    let (items, scores, total) = sort_and_paginate_dirs(dir_results, &context);
                    assert_eq!(total, count);
                    assert_eq!(items.len(), expected_page.len());
                    assert_eq!(
                        scores.iter().map(|score| score.total).collect::<Vec<_>>(),
                        expected_page
                    );
                }
            }
        }
    }

    #[test]
    fn tied_scores_paginate_deterministically() {
        let paths: Vec<_> = (0..16_386)
            .map(|index| format!("src/controller/{index:05}/contrller.rs"))
            .collect();
        let mut files: Vec<_> = paths
            .iter()
            .map(|path| FileItem::new_raw(path.rfind('/').unwrap() as u16 + 1, 0, 1, None, false))
            .collect();
        let (store, strings) =
            crate::simd_path::build_chunked_path_store_from_strings(&paths, &files);
        for (file, path) in files.iter_mut().zip(strings) {
            file.set_path(path);
        }
        let arena = store.as_arena_ptr();
        let parser = QueryParser::default();
        let query = parser.parse("");
        let page = |shuffle: usize, offset: usize| {
            let mut results: Vec<_> = files.iter().map(|file| (file, Score::default())).collect();
            results.rotate_left(shuffle);
            results.reverse();
            let context = ScoringContext {
                max_typos: 0,
                combo_boost_score_multiplier: 0,
                min_combo_count: 0,
                pagination: PaginationArgs { offset, limit: 8 },
                ..test_context(&query)
            };
            let best = best_in_chunk(results.into_iter(), offset + 8, |score| score.total);
            sort_and_paginate(best, &context, |s| s.total).0
        };
        for offset in [0, 8, 16] {
            let expected: Vec<_> = files[offset..offset + 8].iter().collect();
            for shuffle in [0, 7, 1500, 2999] {
                let actual = page(shuffle, offset);
                assert_eq!(actual.len(), expected.len());
                assert!(
                    actual
                        .iter()
                        .zip(&expected)
                        .all(|(a, b)| std::ptr::eq(*a, *b)),
                    "offset={offset} shuffle={shuffle}"
                );
            }
        }

        let query = parser.parse("controller");
        let mut context = ScoringContext {
            combo_boost_score_multiplier: 0,
            min_combo_count: 0,
            ..test_context(&query)
        };
        let path_matches = PathMatcher::files(
            &["controller"],
            &neo_frizbee::Config {
                max_typos: Some(context.max_typos),
                sort: neo_frizbee::SortStrategy::Unsorted,
                scoring: Scoring {
                    capitalization_bonus: 0,
                    matching_case_bonus: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .match_files(&FileItems::All(&files), context.max_threads, arena);
        assert_eq!(path_matches.iter().flatten().count(), files.len());
        assert!(path_matches.iter().flatten().all(|matched| {
            (matched.end_col as usize)
                < files[matched.index as usize].filename_offset_in_relative_path()
        }));
        let (expected, expected_scores, total) = FileQuery::new(&context).search(
            &files,
            files.len() / 2,
            LayerViews::uniform(arena),
            &[(files.len() / 2, files.len(), 1, arena)],
        );
        assert_eq!(total, files.len());
        assert!(
            expected_scores.iter().all(|score| {
                score.total == expected_scores[0].total
                    && score.filename_bonus > 0
                    && !score.exact_match
                    && score.match_type == "fuzzy_filename"
            }),
            "first scores: {:?}",
            &expected_scores[..3]
        );
        for offset in [0, 49, 500] {
            context.pagination = PaginationArgs { offset, limit: 50 };
            for max_threads in [1, 4] {
                context.max_threads = max_threads;
                let (items, scores, matched) = FileQuery::new(&context).search(
                    &files,
                    files.len() / 2,
                    LayerViews::uniform(arena),
                    &[(files.len() / 2, files.len(), 1, arena)],
                );
                assert_eq!(matched, total);
                assert_eq!(items.len(), 50);
                assert!(
                    items
                        .iter()
                        .zip(&expected[offset..offset + 50])
                        .all(|(a, b)| std::ptr::eq(*a, *b))
                );
                assert_eq!(scores, &expected_scores[offset..offset + 50]);
            }
        }
    }

    fn make_test_files(
        specs: &[(&str, i32, u64)],
    ) -> (Vec<(FileItem, Score)>, crate::simd_path::ChunkedPathStore) {
        let paths: Vec<_> = specs.iter().map(|s| s.0).collect();
        let (files, store) = test_files(&paths);
        let result = files
            .into_iter()
            .zip(specs)
            .map(|(mut file, &(_, total, modified))| {
                file.modified = modified;
                (
                    file,
                    Score {
                        total,
                        base_score: total,
                        match_type: "test",
                        ..Score::default()
                    },
                )
            })
            .collect();
        (result, store)
    }

    #[test]
    fn test_partial_sort_descending() {
        // Create test data with known scores
        let (test_data, store) = make_test_files(&[
            ("file1.rs", 100, 1000),
            ("file2.rs", 200, 2000),
            ("file3.rs", 50, 3000),
            ("file4.rs", 300, 4000),
            ("file5.rs", 150, 5000),
            ("file6.rs", 250, 6000),
            ("file7.rs", 80, 7000),
            ("file8.rs", 180, 8000),
            ("file9.rs", 120, 9000),
            ("file10.rs", 90, 10000),
        ]);
        let arena = store.as_arena_ptr();

        // Convert to references like the actual function uses
        let results: Vec<(&FileItem, Score)> = test_data
            .iter()
            .map(|(file, score)| (file, score.clone()))
            .collect();

        let query_str = "test";
        let parser = QueryParser::default();
        let query = parser.parse(query_str);
        let context = test_context(&query);

        // Test with full sort - returns all results sorted descending
        let (items, scores, total) = sort_and_paginate(results.clone(), &context, |s| s.total);

        // Should return all 10 items sorted by score descending
        assert_eq!(total, 10);
        assert_eq!(scores.len(), 10);
        assert_eq!(scores[0].total, 300, "First should be highest score");
        assert_eq!(scores[1].total, 250, "Second should be second highest");
        assert_eq!(scores[2].total, 200, "Third should be third highest");

        // Verify the files match
        assert_eq!(items[0].relative_path_in(arena), "file4.rs");
        assert_eq!(items[1].relative_path_in(arena), "file6.rs");
        assert_eq!(items[2].relative_path_in(arena), "file2.rs");
    }

    #[test]
    fn test_partial_sort_with_same_scores() {
        // Test tiebreaker with modified time
        let (test_data, _arena) = make_test_files(&[
            ("file1.rs", 100, 5000), // Same score, older
            ("file2.rs", 100, 8000), // Same score, newer
            ("file3.rs", 100, 3000), // Same score, oldest
            ("file4.rs", 200, 1000),
            ("file5.rs", 200, 9000), // Higher score, newest
        ]);

        let results: Vec<(&FileItem, Score)> = test_data
            .iter()
            .map(|(file, score)| (file, score.clone()))
            .collect();

        let query_str = "test";
        let parser = QueryParser::default();
        let query = parser.parse(query_str);
        let context = test_context(&query);

        let (items, scores, _) = sort_and_paginate(results, &context, |s| s.total);

        // Should return all 5 items sorted: 200(9000), 200(1000), 100(8000), 100(5000), 100(3000)
        assert_eq!(scores.len(), 5);
        assert_eq!(scores[0].total, 200);
        assert_eq!(items[0].modified, 9000, "First 200 should be newest");
        assert_eq!(scores[1].total, 200);
        assert_eq!(items[1].modified, 1000, "Second 200 should be older");
        assert_eq!(scores[2].total, 100);
        assert_eq!(items[2].modified, 8000, "First 100 should be newest");
        assert_eq!(scores[3].total, 100);
        assert_eq!(items[3].modified, 5000);
        assert_eq!(scores[4].total, 100);
        assert_eq!(items[4].modified, 3000, "Last 100 should be oldest");
    }

    #[test]
    fn first_page_includes_every_hit_when_all_fit() {
        let (test_data, store) = make_test_files(&[
            ("file1.rs", 100, 1000),
            ("file2.rs", 200, 2000),
            ("file3.rs", 50, 3000),
        ]);
        let arena = store.as_arena_ptr();

        let results: Vec<(&FileItem, Score)> = test_data
            .iter()
            .map(|(file, score)| (file, score.clone()))
            .collect();

        let query_str = "test";
        let parser = QueryParser::default();
        let query = parser.parse(query_str);
        let context = test_context(&query);

        let (items, scores, _) = sort_and_paginate(results, &context, |s| s.total);

        assert_eq!(scores.len(), 3);
        assert_eq!(scores[0].total, 200);
        assert_eq!(scores[1].total, 100);
        assert_eq!(scores[2].total, 50);
        assert_eq!(items[0].relative_path_in(arena), "file2.rs");
        assert_eq!(items[1].relative_path_in(arena), "file1.rs");
        assert_eq!(items[2].relative_path_in(arena), "file3.rs");
    }
}

#[cfg(test)]
mod filename_bonus_tests {
    use super::*;
    use crate::types::PaginationArgs;
    use fff_query_parser::QueryParser;

    #[test]
    fn unicode_highlights_use_the_matchers_byte_positions() {
        let path = "雪🦀/Café_xyz.rs";
        let (files, store) = test_files(&[path]);
        let arenas = LayerViews::uniform(store.as_arena_ptr());
        for (parts, expected) in [
            (vec!["xyz"], vec!["xyz"]),
            (vec!["Café"], vec!["Café"]),
            (vec!["xyz", "Café", "fé"], vec!["Café", "xyz"]),
            (vec!["雪", "🦀"], vec!["雪🦀"]),
        ] {
            let ranges = PathMatcher::files(&parts, &match_config(&parts, 0))
                .highlights(&[&files[0]], arenas);
            let highlighted: Vec<_> = ranges[0]
                .iter()
                .map(|&(start, end)| &path[start as usize..end as usize])
                .collect();
            assert_eq!(highlighted, expected, "{parts:?}");
        }
    }

    #[test]
    fn reused_matchers_preserve_page_highlights() {
        let long = format!("{}ui/Café_Controller.rs", "深い/".repeat(90));
        let (files, store) = test_files(&["ui/controller.rs", &long, "ui/controller_tests.rs"]);
        let arenas = LayerViews::uniform(store.as_arena_ptr());
        let parser = QueryParser::default();
        for text in [
            "ui controller",
            "ui ui controller roll",
            "controller control ler",
            "Café fé",
            "X ui controller",
            "ui Café",
            "Controller",
            "ui ctrl rs",
        ] {
            let query = parser.parse(text);
            let ctx = test_context(&query);
            let mut search = FileQuery::new(&ctx);
            let (items, _, _) = search.search(&files, files.len(), arenas, &[]);
            assert!(!items.is_empty(), "{text}");
            let paths: Vec<_> = items
                .iter()
                .map(|file| file.relative_path_in(store.as_arena_ptr()))
                .collect();
            let parts = valid_parts(fuzzy_parts(&query).unwrap());
            let config = match_config(&parts, ctx.max_typos);
            let mut expected = vec![std::collections::BTreeSet::new(); items.len()];
            for (i, &part) in parts.iter().enumerate() {
                let mut matcher = neo_frizbee::Matcher::new(part, &part_config(config, i, part));
                for hit in matcher.match_list_indices(&paths) {
                    expected[hit.index as usize].extend(hit.indices);
                }
            }
            let ranges = expected
                .into_iter()
                .zip(&paths)
                .map(|(set, path)| byte_ranges(path, set))
                .collect::<Vec<_>>();
            assert_eq!(search.highlights(&items, arenas), ranges, "{text}");
        }
    }

    #[test]
    fn page_highlights_use_each_files_arena() {
        let base_path = "src/ui_controller.rs";
        let overflow_path = "other/test_controller.rs";
        let (base, store) = test_files(&[base_path]);
        let (mut overflow, _) = test_files(&[overflow_path]);
        let mut layers = crate::index::layers::LayerStack::new(1, 0);
        overflow[0].set_path(layers.session_mut().add_file_immediate(overflow_path, 6));
        overflow[0].set_layer(crate::SESSION_LAYER);
        let ranges = PathMatcher::files(&["controller"], &match_config(&["controller"], 0))
            .highlights(&[&base[0], &overflow[0]], layers.arenas(Some(&store)));
        for (path, ranges) in [base_path, overflow_path].into_iter().zip(ranges) {
            let start = path.find("controller").unwrap() as u32;
            assert_eq!(ranges.as_slice(), &[(start, start + 10)]);
        }
    }

    #[test]
    fn distance_scoring_handles_repeated_and_unknown_parents() {
        let paths = [
            "src/widgets/file_a.rs",
            "src/widgets/file_b.rs",
            "src/file_c.rs",
            "tests/file_d.rs",
        ];
        let (mut files, store) = test_files(&paths);
        let arena = store.as_arena_ptr();
        files[0].parent_dir_index = 0;
        files[1].parent_dir_index = 0;
        let parser = QueryParser::default();
        let query = parser.parse("file");
        let current_file = Some("src/widgets/current.rs");
        let context = ScoringContext {
            current_file,
            max_typos: 0,
            combo_boost_score_multiplier: 0,
            min_combo_count: 0,
            pagination: PaginationArgs {
                offset: 0,
                limit: 50,
            },
            ..test_context(&query)
        };
        let (results, _) = match_and_score_in_arena::<true>(
            &files,
            &context,
            arena,
            &["file"],
            &mut FileQuery::new(&context).matcher,
        );
        assert_eq!(results.len(), files.len());
        for (file, score) in results {
            assert_eq!(
                score.distance_penalty,
                crate::path_utils::calculate_distance_penalty(
                    current_file,
                    &file.dir_str_in(arena)
                )
            );
        }
    }

    fn make_files_with_frecency(
        specs: &[(&str, i16)],
    ) -> (Vec<FileItem>, crate::simd_path::ChunkedPathStore) {
        let paths: Vec<_> = specs.iter().map(|s| s.0).collect();
        let (mut files, store) = test_files(&paths);
        for (file, &(_, score)) in files.iter_mut().zip(specs) {
            file.access_frecency_score = score;
        }
        (files, store)
    }

    fn search(files: &[FileItem], query: &str, arena: ArenaView) -> Vec<(String, Score)> {
        let parser = QueryParser::default();
        let parsed = parser.parse(query);

        let mut ctx = test_context(&parsed);
        ctx.max_typos = (ctx.effective_query().len() as u16 / 4).clamp(2, 6);
        ctx.pagination.limit = 100;
        let (items, scores, _) =
            FileQuery::new(&ctx).search(files, files.len(), LayerViews::uniform(arena), &[]);
        items
            .iter()
            .zip(scores)
            .map(|(f, s)| (f.relative_path_in(arena), s))
            .collect()
    }

    #[test]
    fn test_filename_match_ranks_above_path_only_match() {
        let (files, store) = test_files(&["src/username/handler.rs", "src/username/username.rs"]);
        let arena = store.as_arena_ptr();

        let results = search(&files, "usrnmea", arena);

        assert!(
            results.len() >= 2,
            "both files should match, got {}",
            results.len()
        );
        assert_eq!(
            results[0].0, "src/username/username.rs",
            "filename match should rank first"
        );
        assert!(
            results[0].1.filename_bonus > 0,
            "username.rs should have filename bonus"
        );
        assert_eq!(
            results[1].1.filename_bonus, 0,
            "handler.rs should have no filename bonus"
        );
    }

    #[test]
    fn test_exact_filename_beats_fuzzy_filename() {
        let (files, store) = test_files(&["src/user_name_handler.rs", "src/username.rs"]);
        let arena = store.as_arena_ptr();

        let results = search(&files, "username.rs", arena);

        assert!(results.len() >= 2);
        assert_eq!(
            results[0].0, "src/username.rs",
            "exact filename should rank first"
        );
        assert_eq!(results[0].1.match_type, "exact_filename");
        assert!(results[0].1.filename_bonus > results[1].1.filename_bonus);
    }

    #[test]
    fn test_same_length_filename_no_false_exact() {
        let (files, store) = test_files(&["src/item_sync/file.rs", "src/models/item.rs"]);
        let arena = store.as_arena_ptr();

        let results = search(&files, "item.rs", arena);

        assert!(results.len() >= 2);
        assert_eq!(results[0].0, "src/models/item.rs");
        assert_eq!(results[0].1.match_type, "exact_filename");
        assert_ne!(
            results[1].1.match_type, "exact_filename",
            "file.rs should not get exact_filename"
        );
    }

    #[test]
    fn test_path_separator_disables_filename_bonus() {
        let (files, store) = test_files(&["src/controllers/user.rs"]);
        let arena = store.as_arena_ptr();

        let results = search(&files, "src/user", arena);

        assert!(!results.is_empty());
        assert_eq!(
            results[0].1.filename_bonus, 0,
            "path-like query should not get filename bonus"
        );
    }

    /// Regression: full-path query should rank the near-exact path match first.
    /// https://x.com/mbarneyjr/status/2043474268390817861
    #[test]
    fn test_full_path_query_prefers_closer_filename_match() {
        let (files, store) = make_files_with_frecency(&[
            (
                "test-utils/completion/condition-key/yaml_partial-svc-colon.yml",
                0,
            ),
            (
                "test-utils/test-cases/completion/condition-key/yaml_partial-svc.yml",
                0,
            ),
            (
                "test-utils/action-value/yaml_inline_partial-svc-colon.yml",
                0,
            ),
            (
                "test-utils/completion/action-value/yaml_array_partial-svc-colon.yml",
                0,
            ),
            (
                "test-utils/completion/action-value/yaml_array_partial-svc.yml",
                0,
            ),
            (
                "test-utils/completion/condition-key/yaml_global-tag-keys.yml",
                0,
            ),
            (
                "test-utils/test-cases/completion/condition-key/yaml_partial.yml",
                10,
            ),
        ]);
        let arena = store.as_arena_ptr();

        let results = search(
            &files,
            "t-utils/test-cases/completion/condition-key/yaml_partial-svc.yml",
            arena,
        );

        assert!(!results.is_empty(), "query should match at least one file");

        assert_eq!(
            results[0].0, "test-utils/test-cases/completion/condition-key/yaml_partial-svc.yml",
            "near-exact full-path match should rank first, but got: {} \
             (total={}, base={}, frecency={})",
            results[0].0, results[0].1.total, results[0].1.base_score, results[0].1.frecency_boost,
        );
    }

    // Regression for #652. The old fixed buffer dropped chunks beyond 512 bytes.
    #[test]
    fn test_path_longer_than_512_bytes_does_not_panic_and_matches() {
        let mut long_path = String::new();
        while long_path.len() < 600 {
            long_path.push_str("deeply_nested_directory_segment/");
        }
        long_path.push_str("needle_file.rs");
        assert!(long_path.len() > 512 && long_path.len() < crate::simd_path::PATH_BUF_SIZE);

        let (files, store) = test_files(&[long_path.as_str(), "src/other.rs"]);
        let arena = store.as_arena_ptr();

        let results = search(&files, "needle", arena);

        assert!(
            results.iter().any(|(p, _)| p == &long_path),
            "filename at the tail of a >512-byte path must still match, got: {:?}",
            results.iter().map(|(p, _)| p).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_single_path_matching() {
        let path = "core_workflow_service/kafka_event_consumer/src/ai_part_extraction_request/ai_part_extraction_request_handler.rs";

        let options = neo_frizbee::Config {
            max_typos: Some(2),
            sort: neo_frizbee::SortStrategy::Unsorted,
            ..Default::default()
        };

        let matches = neo_frizbee::Matcher::new("aipart", &options).match_list(&[path]);
        assert!(!matches.is_empty(), "'aipart' should match the path");

        let matches = neo_frizbee::Matcher::new("core", &options).match_list(&[path]);
        assert!(!matches.is_empty(), "'core' should match the path");

        let co_options = neo_frizbee::Config {
            max_typos: Some(2),
            ..options
        };
        let matches = neo_frizbee::Matcher::new("co", &co_options).match_list(&[path]);
        assert!(!matches.is_empty(), "'co' should match the path");
    }

    #[test]
    fn test_lowercase_path_matching() {
        let path = "core_workflow_service/kafka_event_consumer/src/ai_part_extraction_request/ai_part_extraction_request_handler.rs".to_lowercase();

        let options = neo_frizbee::Config {
            max_typos: Some(2),
            sort: neo_frizbee::SortStrategy::Unsorted,
            ..Default::default()
        };

        let matches = neo_frizbee::Matcher::new("co", &options).match_list(&[path.as_str()]);
        assert!(!matches.is_empty(), "'co' should match the lowercase path");

        let matches = neo_frizbee::Matcher::new("core", &options).match_list(&[path.as_str()]);
        assert!(
            !matches.is_empty(),
            "'core' should match the lowercase path"
        );
    }
}

#[cfg(test)]
mod git_recency_scoring_tests {
    use super::*;
    use crate::types::PaginationArgs;
    use fff_query_parser::QueryParser;

    fn make_files(specs: &[(&str, i16)]) -> (Vec<FileItem>, crate::simd_path::ChunkedPathStore) {
        let paths: Vec<_> = specs.iter().map(|s| s.0).collect();
        let (mut files, store) = test_files(&paths);
        for (file, &(_, score)) in files.iter_mut().zip(specs) {
            file.git_recency_score = score;
        }
        (files, store)
    }

    fn search(files: &[FileItem], query: &str, arena: ArenaView) -> Vec<(String, Score)> {
        let parser = QueryParser::default();
        let parsed = parser.parse(query);
        let ctx = ScoringContext {
            pagination: PaginationArgs {
                offset: 0,
                limit: 100,
            },
            ..test_context(&parsed)
        };
        let (items, scores, _) =
            FileQuery::new(&ctx).search(files, files.len(), LayerViews::uniform(arena), &[]);
        items
            .iter()
            .zip(scores)
            .map(|(f, s)| (f.relative_path_in(arena), s))
            .collect()
    }

    #[test]
    fn recency_boost_breaks_ties_between_equal_fuzzy_matches() {
        // Dir names share no letters with the query so both paths fuzzy-match
        // identically and only the recency boost separates them.
        let (files, store) = make_files(&[("src/xxx/handler.rs", 0), ("src/yyy/handler.rs", 5)]);
        let arena = store.as_arena_ptr();

        let results = search(&files, "handler", arena);

        assert!(results.len() >= 2);
        assert_eq!(results[0].0, "src/yyy/handler.rs");
        assert_eq!(results[0].1.git_recency_boost, 5);
        assert_eq!(results[1].1.git_recency_boost, 0);
        assert_eq!(
            results[0].1.total - results[1].1.total,
            5,
            "boost is additive: exactly +1 point per participating commit"
        );
    }

    #[test]
    fn recency_boost_ranks_files_in_frecency_only_mode() {
        let (files, store) = make_files(&[("cold.rs", 0), ("committed.rs", 7)]);
        let arena = store.as_arena_ptr();

        let results = search(&files, "", arena);

        assert_eq!(results[0].0, "committed.rs");
        assert_eq!(results[0].1.git_recency_boost, 7);
        assert_eq!(results[0].1.total, 7);
        assert_eq!(results[0].1.match_type, "frecency");
    }
}

#[cfg(test)]
mod typo_resistance_tests {
    use super::*;
    use crate::types::PaginationArgs;
    use fff_query_parser::QueryParser;

    fn search_with_typos(
        files: &[FileItem],
        query: &str,
        arena: ArenaView,
        max_typos: u16,
    ) -> Vec<String> {
        let parser = QueryParser::default();
        let parsed = parser.parse(query);
        let ctx = ScoringContext {
            max_typos,
            pagination: PaginationArgs {
                offset: 0,
                limit: 100,
            },
            ..test_context(&parsed)
        };
        let (items, _, _) =
            FileQuery::new(&ctx).search(files, files.len(), LayerViews::uniform(arena), &[]);
        items.iter().map(|f| f.relative_path_in(arena)).collect()
    }

    #[test]
    fn test_typo_resistant_long_query() {
        let (files, store) = test_files(&[
            "src/pricing/bid_comparison_supplier_part_cost_modifiers.rs",
            "src/pricing/bid_evaluation_handler.rs",
            "src/pricing/supplier_contract_terms.rs",
            "src/models/purchase_order.rs",
            "src/models/inventory_item.rs",
            "src/controllers/user_controller.rs",
            "src/controllers/admin_controller.rs",
            "src/services/notification_service.rs",
            "src/services/email_dispatcher.rs",
            "src/utils/string_helpers.rs",
            "src/utils/date_formatter.rs",
            "src/db/migration_runner.rs",
            "src/db/connection_pool.rs",
            "src/config/app_settings.rs",
            "src/config/feature_flags.rs",
        ]);
        let arena = store.as_arena_ptr();

        // Exact substring — must always match
        let results = search_with_typos(&files, "bid_comparison", arena, 6);
        assert!(
            results
                .iter()
                .any(|p| p.contains("bid_comparison_supplier_part_cost_modifiers")),
            "exact substring 'bid_comparison' should match, got: {results:?}"
        );

        // Concatenated query with typos — the real-world scenario.
        // "bidcomparsionsupplierpartcostmodfiers" is a smushed version of
        // "bid_comparison_supplier_part_cost_modifiers" with 2 typos
        // (comparison → comparison, modifiers → modifiers).
        let results = search_with_typos(&files, "bidcomparsionsupplierpartcostmodfiers", arena, 6);
        assert!(
            results
                .iter()
                .any(|p| p.contains("bid_comparison_supplier_part_cost_modifiers")),
            "typo query 'bidcomparsionsupplierpartcostmodfiers' should match, got: {results:?}"
        );

        // Shorter typo query
        let results = search_with_typos(&files, "bidcomp", arena, 4);
        assert!(
            results.iter().any(|p| p.contains("bid_comparison")),
            "'bidcomp' should match bid_comparison file, got: {results:?}"
        );

        // Query with missing underscores
        let results = search_with_typos(&files, "supplierpartcost", arena, 6);
        assert!(
            results
                .iter()
                .any(|p| p.contains("bid_comparison_supplier_part_cost_modifiers")),
            "'supplierpartcost' should match, got: {results:?}"
        );
    }
}

#[cfg(test)]
mod constraint_only_query_tests {
    use super::*;
    use crate::types::PaginationArgs;
    use fff_query_parser::QueryParser;

    #[test]
    fn large_frecency_pages_respect_constraints_and_unlimited_results() {
        let mut paths = vec!["clean.rs"; 2 * SCORING_CHUNK_SIZE];
        paths[0] = "modified.rs";
        let (mut files, store) = test_files(&paths);
        let arena = store.as_arena_ptr();
        for file in &mut files {
            file.git_status = Some(crate::git::Status::CURRENT);
        }
        files[0].git_status = Some(crate::git::Status::WT_MODIFIED);

        let parser = QueryParser::default();
        for (text, limit, expected) in [("git:modified", 1, 1), ("", 0, files.len())] {
            let parsed = parser.parse(text);
            let ctx = ScoringContext {
                pagination: PaginationArgs { offset: 0, limit },
                ..test_context(&parsed)
            };
            let (items, _, count) =
                FileQuery::new(&ctx).search(&files, files.len(), LayerViews::uniform(arena), &[]);
            assert_eq!(count, expected);
            assert_eq!(items.len(), expected);
            assert_eq!(items[0].relative_path_in(arena), "modified.rs");
        }
    }

    #[test]
    fn constraint_only_status_modified_alias_returns_filtered_files() {
        let paths = ["a.rs", "b.rs"];
        let (mut files, store) = test_files(&paths);
        let arena = store.as_arena_ptr();
        files[0].git_status = Some(crate::git::Status::WT_MODIFIED);
        files[1].git_status = Some(crate::git::Status::CURRENT);

        let parser = QueryParser::default();
        let parsed = parser.parse("status:modified");

        let ctx = ScoringContext {
            pagination: PaginationArgs {
                offset: 0,
                limit: 50,
            },
            ..test_context(&parsed)
        };

        let (items, _scores, total_matched) =
            FileQuery::new(&ctx).search(&files, files.len(), LayerViews::uniform(arena), &[]);

        assert_eq!(total_matched, 1);
        assert_eq!(items[0].relative_path_in(arena), "a.rs");
    }
}

#[cfg(test)]
fn test_files(paths: &[&str]) -> (Vec<FileItem>, crate::simd_path::ChunkedPathStore) {
    let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(paths.len());
    let files = paths
        .iter()
        .map(|path| {
            let start = path.rfind(std::path::is_separator).map_or(0, |i| i + 1) as u16;
            let mut file = FileItem::new_raw(start, 0, 0, None, false);
            file.set_path(store.add_file_immediate(path, start));
            file
        })
        .collect();
    (files, store.finish())
}

#[cfg(test)]
fn test_context<'q>(query: &'q FFFQuery<'q>) -> ScoringContext<'q> {
    ScoringContext {
        query,
        max_threads: 1,
        max_typos: 2,
        current_file: None,
        last_same_query_match: None,
        project_path: None,
        combo_boost_score_multiplier: 100,
        min_combo_count: 3,
        pagination: crate::types::PaginationArgs {
            offset: 0,
            limit: 0,
        },
    }
}
