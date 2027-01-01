use super::prefilter::{FIRST_RANKED, prefilter_with_filepath_retry};
use super::regex::{RegexMatcher, RegexSink, Scope, build_regex};
use super::sink::{SinkState, prepare_line};
use super::types::{GrepMatch, GrepMode, GrepResult, GrepSearchOptions};
use crate::file_picker::FilePicker;
use crate::index::{
    BigramOverlay, bigram_boundary, fuzzy_candidates, literal_candidates, parse_regex_hir,
    regex_candidates,
};
use crate::simd_string_utils::memmem;
use crate::types::{FileItem, SearchFiles};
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
pub(crate) enum NeedleFinder<'a> {
    CaseSensitive(memchr::memmem::Finder<'a>),
    CaseInsensitive(memmem::Finder<'a>),
}

impl<'a> NeedleFinder<'a> {
    pub(super) fn new(needle: &'a [u8], case_insensitive: bool) -> Self {
        if case_insensitive {
            Self::CaseInsensitive(memmem::Finder::new(needle))
        } else {
            Self::CaseSensitive(memchr::memmem::Finder::new(needle))
        }
    }

    #[inline]
    pub(super) fn find(&self, haystack: &[u8]) -> Option<usize> {
        match self {
            Self::CaseSensitive(finder) => finder.find(haystack),
            Self::CaseInsensitive(finder) => finder.find(haystack),
        }
    }

    #[inline]
    pub(super) fn needle(&self) -> &[u8] {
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

    if case_insensitive {
        effective_pattern.make_ascii_lowercase();
    }
    let literal = match &regex {
        None => Some(effective_pattern.as_str()),
        Some(_) if !is_multiline => super::regex::literal_body(&effective_pattern),
        _ => None,
    };
    // Share the parsed pattern between the index and the window scanner.
    let hir = regex
        .as_ref()
        .filter(|_| literal.is_none() && (bigram_index.is_some() || !is_multiline))
        .and_then(|re| parse_regex_hir(re.as_str(), case_insensitive));
    let bigram_candidates = match literal {
        Some(word) => literal_candidates(bigram_index, bigram_overlay, &[word]),
        None => hir
            .as_ref()
            .and_then(|hir| regex_candidates(bigram_index, bigram_overlay, hir)),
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

    let required = hir
        .as_ref()
        .filter(|_| !is_multiline)
        .and_then(|hir| super::regex::required_text(hir, case_insensitive));
    let literal = literal
        .map(str::as_bytes)
        .or_else(|| required.as_ref().map(|t| t.first.as_slice()));
    let finder = NeedleFinder::new(
        literal.unwrap_or(effective_pattern.as_bytes()),
        case_insensitive,
    );

    let searcher = SearcherBuilder::new()
        .line_number(true)
        .multi_line(is_multiline)
        .build();

    let strategy = if let Some(text) = &required {
        FileSearch::Literal(&finder, text.scope, &text.second)
    } else if literal.is_some() {
        FileSearch::Literal(&finder, Scope::Lines, &[])
    } else {
        FileSearch::WholeFile
    };
    let worker_regex = thread_local::ThreadLocal::new();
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
                    // Share the compiled pattern, with a separate scratch buffer per worker.
                    let re = worker_regex.get_or(|| re.clone());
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

// A newline escape is active after an even number of preceding backslashes.
pub(super) fn replace_newline_escapes(text: &str) -> Option<(String, usize)> {
    let mut result = String::new();
    let mut first = None;
    let mut start = 0;
    for (i, _) in text.match_indices(r"\n") {
        let part = &text[start..i];
        let slashes = part.bytes().rev().take_while(|&b| b == b'\\').count();
        if slashes.is_multiple_of(2) {
            first.get_or_insert(i);
            result.push_str(part);
            result.push('\n');
            start = i + 2;
        }
    }
    let first = first?;
    result.push_str(&text[start..]);
    Some((result, first))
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

    let text = query.raw_query.trim();
    if let Some(suffix) = text.strip_prefix('\\')
        && !parse_grep_query(suffix).constraints.is_empty()
    {
        return suffix.to_owned();
    }
    text.to_owned()
}

#[derive(Clone, Copy)]
pub(crate) struct GrepContext<'a, 'b> {
    pub(crate) picker: &'a FilePicker,
    pub(crate) arenas: crate::index::layers::LayerViews<'a>,
    pub(crate) overlay: Option<&'b BigramOverlay>,
    pub(crate) abort_signal: &'b AtomicBool,
}

pub(super) enum FileSearch<'a> {
    Literal(&'a NeedleFinder<'a>, Scope, &'a [u8]),
    WholeFile,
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
    let files = SearchFiles::new(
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
    let literal = match strategy {
        FileSearch::Literal(finder, scope, second) => Some((finder, scope, second)),
        _ => None,
    };
    let required_byte = match literal {
        Some((NeedleFinder::CaseSensitive(finder), ..)) => {
            finder.needle().first().copied().unwrap_or(0)
        }
        _ => 0,
    };
    #[cfg(unix)]
    let folded = literal
        .filter(|_| !selective)
        .and_then(|(f, ..)| f.smart_case_needle(options, ctx.picker.cache_budget()));
    #[cfg(unix)]
    let candidate = folded.as_ref().map(|word| NeedleFinder::new(word, true));
    #[cfg(unix)]
    let filter = literal.map(|(finder, scope, second)| {
        super::large_file::LiteralFilter::new(
            candidate.as_ref().unwrap_or(finder),
            options,
            scope,
            second,
            ctx.picker.bigram_index().is_some(),
        )
    });
    let readers = thread_local::ThreadLocal::new();
    let small = count <= FIRST_RANKED && !selective && !fuzzy;
    let workers = rayon::current_num_threads();
    let base_chunk = workers * if small { 4 } else { 8 };
    // Limit speculative work when a selective filter leaves expensive fuzzy candidates.
    let max_chunk = if selective && fuzzy {
        base_chunk
    } else {
        (base_chunk * 256).max(8 * 1024)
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
        // Start large tail files early. Restore the ranked order before applying the page limit.
        let order = (workers > 1
            && time_budget.is_none()
            && (!selective || chunk.len() <= 2 * workers)
            && chunk
                .last()
                .is_some_and(|file| file.size >= crate::constants::MAX_INDEXABLE_FILE_SIZE as u64))
        .then(|| {
            let mut indices: Vec<_> = (0..chunk.len()).collect();
            indices.sort_unstable_by_key(|&i| std::cmp::Reverse(chunk[i].size));
            indices
        });
        let next = AtomicUsize::new(0);
        let mut batch: Vec<_> = (0..chunk.len())
            .into_par_iter()
            .map_init(
                || {
                    (
                        search_file.clone(),
                        readers
                            .get_or(|| std::cell::RefCell::new(files.reader(required_byte)))
                            .borrow_mut(),
                        result.matches.len(),
                    )
                },
                |(search, reader, found), i| {
                    let local_idx = order
                        .as_ref()
                        .map_or(i, |indices| indices[next.fetch_add(1, Ordering::Relaxed)]);
                    let file = chunk[local_idx];
                    let idx = start + local_idx;
                    if idx >= first_skipped.load(Ordering::Relaxed) {
                        return None;
                    }
                    // Always consume file zero. The zero cursor means there is no next page.
                    if idx > 0
                        && (ctx.abort_signal.load(Ordering::Relaxed)
                            || (fuzzy || i % 8 == 0)
                                && budget.is_some_and(|b| search_start.elapsed() > b))
                    {
                        first_skipped.fetch_min(idx, Ordering::Relaxed);
                        return None;
                    }
                    let matches = reader.search(
                        file,
                        ctx.arenas.get(file.layer_id()),
                        #[cfg(unix)]
                        filter.as_ref(),
                        |bytes| {
                            #[cfg(not(unix))]
                            if literal.is_some_and(|(finder, ..)| finder.find(bytes).is_none()) {
                                return Vec::new();
                            }
                            search(file, bytes)
                        },
                    )?;
                    if matches.is_empty() {
                        return None;
                    }
                    // Each forward job visits files in order. Once it fills a page, later files
                    // cannot contribute even if every earlier job returns no matches.
                    *found += matches.len();
                    if order.is_none() && *found >= options.page_limit {
                        first_skipped.fetch_min(idx + 1, Ordering::Relaxed);
                    }
                    Some((idx, file, matches))
                },
            )
            .flatten_iter()
            .collect();
        if order.is_some() {
            batch.sort_unstable_by_key(|&(index, _, _)| index);
        }

        let found = !batch.is_empty();
        if result.append_batch(batch, options, count, first_skipped.load(Ordering::Relaxed)) {
            return result;
        }

        // Grow gradually so a few misses cannot schedule the entire tree.
        let shrink = (selective || small) && result.matches.len() >= options.page_limit / 4;
        chunk_size = if found && shrink {
            base_chunk
        } else {
            (chunk_size * 2).min(max_chunk)
        };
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
    fn an_empty_pattern_unescapes_only_constraint_syntax() {
        let mut query = parse_grep_query("");
        for (raw, expected) in [
            ("", ""),
            ("  *.rs  ", "*.rs"),
            ("  \\*.rs ", "*.rs"),
            ("\\", "\\"),
            ("\\text", "\\text"),
            ("étude", "étude"),
        ] {
            query.raw_query = raw;
            assert_eq!(extract_grep_text(&query), expected);
        }
        assert_eq!(
            extract_grep_text(&parse_grep_query("first *.rs last")),
            "first last"
        );
    }

    #[test]
    fn needle_offsets_use_the_original_origin_and_the_exact_line_suffix() {
        let suffix = Some(3);
        for insensitive in [false, true] {
            let finder = NeedleFinder::new(b"abc", insensitive);
            let text = b"abc xx abc";
            let hit = finder.find_at(text, 3).unwrap().unwrap();
            assert_eq!((hit.start(), hit.end()), (7, 10));
            assert_eq!(finder.find_at(text, text.len()).unwrap(), None);
            assert_eq!(
                finder.line_terminator(),
                Some(fff_grep::LineTerminator::byte(b'\n'))
            );

            let multi = NeedleFinder::new(b"abc\nend", insensitive);
            assert_eq!(multi.offsets(text, suffix).as_slice(), [(7, 10)]);
            assert_eq!(!multi.offsets(b"xx AbC", suffix).is_empty(), insensitive);
            assert!(multi.offsets(b"abc!", suffix).is_empty());
            assert!(multi.offsets(b"ab", suffix).is_empty());
        }
        let leading = NeedleFinder::new(b"\nabc", false);
        assert!(leading.offsets(b"line", Some(0)).is_empty());
    }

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
