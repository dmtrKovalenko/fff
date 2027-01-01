use super::prefilter::prefilter_with_filepath_retry;
use super::regex::{RegexMatcher, RegexSink, build_regex};
use super::sink::{SinkState, prepare_line};
use super::types::{GrepMatch, GrepMode, GrepResult, GrepSearchOptions};
use crate::file_picker::FilePicker;
use crate::index::{
    BigramOverlay, bigram_boundary, fuzzy_candidates, literal_candidates, regex_candidates,
};
use crate::simd_string_utils::memmem;
use crate::types::{FileItem, SearchBuffer, SearchFiles};
use fff_grep::{
    Searcher, SearcherBuilder, Sink, SinkMatch,
    matcher::{Match, Matcher, NoError},
};
use fff_query_parser::{FFFQuery, GrepConfig, QueryParser};
use rayon::prelude::*;
use smallvec::SmallVec;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tracing::Level;

#[allow(clippy::large_enum_variant)]
pub(super) enum NeedleFinder<'a> {
    CaseSensitive(memchr::memmem::Finder<'a>),
    CaseInsensitive(memmem::Finder<'a>),
}

impl<'a> NeedleFinder<'a> {
    fn new(needle: &'a [u8], case_insensitive: bool) -> Self {
        if case_insensitive {
            Self::CaseInsensitive(memmem::Finder::new(needle))
        } else {
            Self::CaseSensitive(memchr::memmem::Finder::new(needle))
        }
    }

    #[inline]
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        match self {
            Self::CaseSensitive(finder) => finder.find(haystack),
            Self::CaseInsensitive(finder) => finder.find(haystack),
        }
    }

    #[inline]
    fn needle(&self) -> &[u8] {
        match self {
            Self::CaseSensitive(finder) => finder.needle(),
            Self::CaseInsensitive(finder) => finder.needle(),
        }
    }

    #[inline]
    fn eq_fold(&self, haystack: &[u8], needle_seg: &[u8]) -> bool {
        match self {
            Self::CaseSensitive(_) => haystack == needle_seg,
            Self::CaseInsensitive(_) => haystack.eq_ignore_ascii_case(needle_seg),
        }
    }

    #[inline]
    fn offsets(&self, line: &[u8], first_segment: Option<usize>) -> SmallVec<[(u32, u32); 4]> {
        let mut offsets = SmallVec::new();
        if let Some(len) = first_segment {
            // The first segment of a multiline match must end at the line boundary.
            if len > 0
                && let Some(start) = line.len().checked_sub(len)
                && self.eq_fold(&line[start..], &self.needle()[..len])
            {
                offsets.push((start as u32, line.len() as u32));
            }
        } else {
            let len = self.needle().len();
            let mut from = 0;
            while from < line.len()
                && let Some(pos) = self.find(&line[from..])
            {
                let start = from + pos;
                offsets.push((start as u32, (start + len) as u32));
                from = start + 1; // Include overlapping matches.
            }
        }
        offsets
    }
}

impl Matcher for NeedleFinder<'_> {
    type Error = NoError;

    #[inline]
    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, NoError> {
        let hay = &haystack[at..];
        Ok(self
            .find(hay)
            .map(|pos| Match::new(at + pos, at + pos + self.needle().len())))
    }

    #[inline]
    fn line_terminator(&self) -> Option<fff_grep::LineTerminator> {
        Some(fff_grep::LineTerminator::byte(b'\n'))
    }
}

struct PlainTextSink<'r> {
    state: SinkState<'r>,
    finder: &'r NeedleFinder<'r>,
    multiline_segment_len: Option<usize>,
}

impl Sink for PlainTextSink<'_> {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        searcher: &Searcher,
        sink_match: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let (line, display) = prepare_line(searcher, sink_match);
        let offsets = self.finder.offsets(display, self.multiline_segment_len);
        Ok(self
            .state
            .push_match(sink_match, line, display, offsets, None))
    }
}

#[tracing::instrument(skip_all, fields(file_count = ctx.picker.get_files().len()))]
pub(crate) fn grep_search<'a>(
    ctx: GrepContext<'a, '_>,
    query: &FFFQuery<'_>,
    options: &GrepSearchOptions,
) -> GrepResult<'a> {
    let result = grep_search_parsed(ctx, query, options);

    // Constraint parsing can swallow tokens the user meant literally (e.g. `!=`
    // becoming an exclusion). If the constrained search scanned everything and
    // found nothing, retry the whole raw query as literal text. This also holds
    // for later pages: an empty full scan at offset 0 stays empty at any offset,
    // so paging offsets consistently index the literal search's file list.
    let full_scan_empty = result.matches.is_empty() && result.next_file_offset == 0;
    if !full_scan_empty
        || query.constraints.is_empty()
        || options.mode == GrepMode::Regex
        || options.classify_definitions == super::DefinitionMode::DefinitionOnly
        || ctx.abort_signal.load(Ordering::Relaxed)
    {
        return result;
    }

    // An empty section must not trigger a literal retry when the query matched the other section.
    if options.classify_definitions.is_filtered() {
        let probe = GrepSearchOptions {
            file_offset: 0,
            page_limit: 1,
            classify_definitions: Default::default(),
            ..options.clone()
        };
        let unfiltered = grep_search_parsed(ctx, query, &probe);
        if !unfiltered.matches.is_empty() || unfiltered.next_file_offset != 0 {
            return result;
        }
    }

    let raw = query.raw_query.trim();
    if raw.is_empty() {
        return result;
    }

    // Keep any explicit FilePath scope (AI mode `path/to/file.ext` prefix) so the
    // fallback can't leak matches outside the file the user pinned. Only the
    // swallowed operator/glob tokens are dropped. See issue #756.
    let scoped_constraints: fff_query_parser::ConstraintVec<'_> = query
        .constraints
        .iter()
        .filter(|c| matches!(c, fff_query_parser::Constraint::FilePath(_)))
        .cloned()
        .collect();

    let literal_query = FFFQuery {
        raw_query: query.raw_query,
        constraints: scoped_constraints,
        fuzzy_query: fff_query_parser::FuzzyQuery::Text(raw),
        location: None,
    };

    let mut fallback = grep_search_parsed(ctx, &literal_query, options);

    if fallback.matches.is_empty() {
        result
    } else {
        fallback.literal_fallback = true;
        fallback
    }
}

fn grep_search_parsed<'a>(
    ctx: GrepContext<'a, '_>,
    query: &FFFQuery<'_>,
    options: &GrepSearchOptions,
) -> GrepResult<'a> {
    let files = ctx.picker.get_files();
    let total_files = ctx.picker.live_file_count();
    let arenas = ctx.arenas;
    let bigram_index = ctx.picker.bigram_index();
    let bigram_overlay = ctx.overlay;
    let constraints_from_query = &query.constraints[..];

    let grep_text = extract_grep_text(query);
    if grep_text.is_empty() {
        return GrepResult::empty(total_files, total_files);
    }

    let casing = options.effective_casing();
    let case_insensitive = casing.is_insensitive_for(&grep_text);

    let base_count = bigram_boundary(bigram_overlay, files.len());

    let mut regex_fallback_error: Option<String> = None;
    let regex = match options.mode {
        GrepMode::PlainText => None,
        GrepMode::Fuzzy => {
            let bigram_candidates = fuzzy_candidates(bigram_index, bigram_overlay, &grep_text);

            let (mut files_to_search, filtered_file_count) = prefilter_with_filepath_retry(
                files,
                constraints_from_query,
                bigram_candidates.as_deref(),
                base_count,
                options,
                arenas,
            );

            if files_to_search.is_empty() {
                return GrepResult::empty(total_files, filtered_file_count);
            }

            return super::fuzzy_grep::fuzzy_grep_search(
                &grep_text,
                &mut files_to_search,
                options,
                ctx,
                filtered_file_count,
                case_insensitive,
            );
        }
        GrepMode::Regex => build_regex(&grep_text, casing)
            .inspect_err(|err| {
                tracing::warn!("Regex compilation failed for {}. Error {}", grep_text, err);

                regex_fallback_error = Some(err.to_string());
            })
            .ok(),
    };

    let (multiline_segment_len, mut effective_pattern) = match replace_newline_escapes(&grep_text) {
        Some((replaced, first_newline_pos)) => (Some(first_newline_pos), replaced),
        None => (None, grep_text),
    };

    let is_multiline = multiline_segment_len.is_some();

    // when there is multiple line requested automatically expand the context to include all the lines
    let after_context = if is_multiline && regex.is_none() && options.after_context == 0 {
        effective_pattern.bytes().filter(|&b| b == b'\n').count()
    } else {
        options.after_context
    };

    // PlainText (or regex-fallback-to-plain): literal bigram query.
    // Regex: decompose the pattern HIR into an AND/OR bigram query tree.
    let bigram_candidates = if regex.is_none() {
        literal_candidates(bigram_index, bigram_overlay, &[&effective_pattern])
    } else {
        regex_candidates(bigram_index, bigram_overlay, &effective_pattern)
    };

    let (mut files_to_search, filtered_file_count) = prefilter_with_filepath_retry(
        files,
        constraints_from_query,
        bigram_candidates.as_deref(),
        base_count,
        options,
        arenas,
    );

    if files_to_search.is_empty() {
        return GrepResult {
            regex_fallback_error,
            ..GrepResult::empty(total_files, filtered_file_count)
        };
    }

    if case_insensitive {
        effective_pattern.make_ascii_lowercase();
    }
    let finder = NeedleFinder::new(effective_pattern.as_bytes(), case_insensitive);

    let searcher = SearcherBuilder::new()
        .line_number(true)
        .multi_line(is_multiline)
        .build();

    let strategy = if regex.is_some() {
        FileSearch::Regex
    } else {
        FileSearch::Literal(&finder)
    };
    let mut result = perform_grep(
        &mut files_to_search,
        options,
        ctx,
        filtered_file_count,
        strategy,
        |file, file_bytes| {
            let state = SinkState::new(file, options, after_context);
            match regex {
                Some(ref re) => {
                    let regex_matcher = RegexMatcher {
                        regex: re,
                        is_multiline,
                    };
                    let mut sink = RegexSink { state, re };
                    if let Err(e) = searcher.search_slice(&regex_matcher, file_bytes, &mut sink) {
                        tracing::error!(error = %e, "Grep (regex) search failed");
                    }
                    sink.state.matches
                }
                None => {
                    let mut sink = PlainTextSink {
                        state,
                        finder: &finder,
                        multiline_segment_len,
                    };
                    if let Err(e) = searcher.search_slice(&finder, file_bytes, &mut sink) {
                        tracing::error!(error = %e, "Grep (plain text) search failed");
                    }
                    sink.state.matches
                }
            }
        },
    );
    result.regex_fallback_error = regex_fallback_error;
    result
}

/// Replace unescaped `\n` escapes with real newlines in a single pass.
///
/// Returns `Some((replaced, first_newline_pos))` when the pattern contained at
/// least one real `\n` escape (the user wants multiline search), where
/// `first_newline_pos` is the byte offset of the first inserted newline in the
/// replaced string. Returns `None` when nothing had to be replaced: `\\n` is
/// preserved as-is (escaped backslash + literal `n`, e.g. `\\nvim-data`).
pub(super) fn replace_newline_escapes(text: &str) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut first_newline_pos: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'n' {
                // Odd number of consecutive backslashes before 'n' -> real \n escape
                let mut backslash_count = 1;
                while backslash_count <= i && bytes[i - backslash_count] == b'\\' {
                    backslash_count += 1;
                }
                if backslash_count % 2 == 1 {
                    first_newline_pos.get_or_insert(result.len());
                    result.push(b'\n');
                    i += 2;
                    continue;
                }
            }
            result.push(bytes[i]);
            i += 1;
        } else {
            result.push(bytes[i]);
            i += 1;
        }
    }

    let first_newline_pos = first_newline_pos?;
    let replaced = String::from_utf8(result).unwrap_or_else(|_| text.to_string());
    Some((replaced, first_newline_pos))
}

pub fn parse_grep_query(query: &str) -> FFFQuery<'_> {
    let parser = QueryParser::new(GrepConfig);
    parser.parse(query)
}

/// Extract the grep pattern text from the parsed query: all non-constraint
/// tokens joined with spaces, e.g. `"name = *.rs someth"` -> `"name = someth"`
/// with constraint `Extension("rs")`.
fn extract_grep_text(query: &FFFQuery<'_>) -> String {
    if !matches!(query.fuzzy_query, fff_query_parser::FuzzyQuery::Empty) {
        return query.grep_text();
    }

    // if constraint-only or empty query we use raw_query for backslash-escape handling
    let t = query.raw_query.trim();
    if t.starts_with('\\') && t.len() > 1 {
        let suffix = &t[1..];
        let parser = QueryParser::new(GrepConfig);
        if !parser.parse(suffix).constraints.is_empty() {
            return suffix.to_string();
        }
    }
    t.to_string()
}

#[derive(Clone, Copy)]
pub(crate) struct GrepContext<'a, 'b> {
    pub(crate) picker: &'a FilePicker,
    pub(crate) arenas: crate::index::layers::LayerViews<'a>,
    pub(crate) overlay: Option<&'b BigramOverlay>,
    pub(crate) abort_signal: &'b AtomicBool,
}

pub(super) enum FileSearch<'a> {
    Literal(&'a NeedleFinder<'a>),
    Regex,
    Multi,
    Fuzzy,
}

#[tracing::instrument(
    skip_all,
    level = Level::DEBUG,
    fields(prefiltered_count = files_to_search.len())
)]
pub(super) fn perform_grep<'a>(
    files_to_search: &mut super::prefilter::RankedFiles<'a>,
    options: &GrepSearchOptions,
    ctx: GrepContext<'a, '_>,
    filtered_file_count: usize,
    strategy: FileSearch<'_>,
    search_file: impl FnMut(&FileItem, &[u8]) -> Vec<GrepMatch> + Sync + Clone,
) -> GrepResult<'a> {
    let count = files_to_search.len();
    let total_files = ctx.picker.live_file_count();
    let mut result = GrepResult::empty(total_files, filtered_file_count);
    let reader = SearchFiles::new(
        ctx.picker.base_path(),
        ctx.picker.cache_budget(),
        count,
        options.max_file_size,
        ctx.picker.follows_symlinks(),
        ctx.picker.is_watcher_ready(),
    );
    let time_budget = (options.time_budget_ms > 0)
        .then(|| std::time::Duration::from_millis(options.time_budget_ms));
    let search_start = std::time::Instant::now();
    let first_skipped = AtomicUsize::new(usize::MAX);
    let fuzzy = matches!(strategy, FileSearch::Fuzzy);
    let selective = count * 2 < total_files;
    let base_chunk = rayon::current_num_threads() * 4;
    // Limit speculative work when a selective filter leaves expensive fuzzy candidates.
    let max_chunk = match (selective, fuzzy) {
        (true, true) => base_chunk,
        (true, false) => base_chunk * 8,
        (false, _) => (base_chunk * 256).max(8 * 1024),
    };
    let mut chunk_size = if options.page_limit == usize::MAX && time_budget.is_none() {
        max_chunk
    } else {
        base_chunk
    };
    let mut start = 0;
    while start < count {
        let end = (start + chunk_size).min(count);
        let chunk = files_to_search.batch(start..end);
        let budget = time_budget
            .filter(|_| fuzzy || options.enforce_time_budget || result.matches.len() > 1);
        let batch: Vec<_> = chunk
            .par_iter()
            .enumerate()
            .map_init(
                || (search_file.clone(), SearchBuffer::default(), false),
                |(search, scratch, aborted), (local_idx, &file)| {
                    let idx = start + local_idx;
                    // Always consume file zero. The zero cursor means there is no next page.
                    if idx > 0 && !*aborted && (fuzzy || local_idx % 8 == 0) {
                        *aborted = ctx.abort_signal.load(Ordering::Relaxed)
                            || budget.is_some_and(|b| search_start.elapsed() > b);
                    }
                    if *aborted {
                        first_skipped.fetch_min(idx, Ordering::Relaxed);
                        return None;
                    }
                    let bytes = reader.read(file, ctx.arenas.get(file.layer_id()), scratch)?;
                    if let FileSearch::Literal(finder) = strategy {
                        finder.find(bytes)?;
                    }
                    let matches = search(file, bytes);
                    (!matches.is_empty()).then_some((idx, file, matches))
                },
            )
            .flatten_iter()
            .collect();

        chunk_size = if selective && !batch.is_empty() {
            base_chunk
        } else {
            (chunk_size * 2).min(max_chunk)
        };
        if result.append_batch(batch, options, count, first_skipped.load(Ordering::Relaxed)) {
            return result;
        }
        start = end;
    }

    // Fuzzy callers use the last matched position on a partial final page.
    if !fuzzy || result.files.is_empty() {
        result.total_files_searched = count;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::DefinitionMode;
    use std::path::Path;

    #[test]
    fn sinks_stop_when_the_retained_match_limit_is_reached() {
        struct Counted<'a> {
            inner: PlainTextSink<'a>,
            candidates: usize,
        }

        impl Sink for Counted<'_> {
            type Error = std::io::Error;

            fn matched(
                &mut self,
                searcher: &Searcher,
                mat: &SinkMatch<'_>,
            ) -> Result<bool, Self::Error> {
                self.candidates += 1;
                self.inner.matched(searcher, mat)
            }
        }

        let file =
            FileItem::new_from_walk_parts(Path::new("file.rs"), Path::new("."), None, 100, 0).0;
        let finder = NeedleFinder::new(b"Needle", false);
        for source in [
            "Needle();\nfn Needle() {}\nNeedle();\n",
            "fn Needle() {}\nNeedle();\nfn NeedleMore() {}\n",
        ] {
            for mode in [
                DefinitionMode::Off,
                DefinitionMode::Classify,
                DefinitionMode::DefinitionOnly,
                DefinitionMode::UsageOnly,
            ] {
                let first_is_definition = source.starts_with("fn ");
                let expected_candidates = if mode.retains(first_is_definition) {
                    1
                } else {
                    2
                };
                let options = GrepSearchOptions {
                    classify_definitions: mode,
                    max_matches_per_file: 1,
                    ..Default::default()
                };
                let mut sink = Counted {
                    inner: PlainTextSink {
                        state: SinkState::new(&file, &options, 0),
                        finder: &finder,
                        multiline_segment_len: None,
                    },
                    candidates: 0,
                };
                SearcherBuilder::new()
                    .line_number(true)
                    .build()
                    .search_slice(&finder, source.as_bytes(), &mut sink)
                    .unwrap();
                assert_eq!(sink.candidates, expected_candidates, "{mode:?}: {source}");
                assert_eq!(sink.inner.state.matches.len(), 1);
            }
        }
    }
}
