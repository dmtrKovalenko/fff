use super::grep::{FileSearch, GrepContext, perform_grep};
use super::prefilter::prefilter_files;
use super::sink::{SinkState, prepare_line};
use super::types::{GrepResult, GrepSearchOptions};
use crate::index::{bigram_boundary, literal_candidates};
use aho_corasick::AhoCorasick;
use fff_grep::{
    Searcher, SearcherBuilder, Sink, SinkMatch,
    matcher::{Match, Matcher, NoError},
};

/// A `grep_matcher::Matcher` backed by Aho-Corasick for multi-pattern search.
///
/// Finds the first occurrence of any pattern starting at the given offset.
/// Always reports `\n` as the line terminator for the fast candidate-line path.
struct AhoCorasickMatcher<'a> {
    ac: &'a AhoCorasick,
}

impl Matcher for AhoCorasickMatcher<'_> {
    type Error = NoError;

    #[inline]
    fn find_at(&self, haystack: &[u8], at: usize) -> std::result::Result<Option<Match>, NoError> {
        let hay = &haystack[at..];
        let found: Option<aho_corasick::Match> = self.ac.find(hay);
        Ok(found.map(|m| Match::new(at + m.start(), at + m.end())))
    }

    #[inline]
    fn line_terminator(&self) -> Option<fff_grep::LineTerminator> {
        Some(fff_grep::LineTerminator::byte(b'\n'))
    }
}

/// Sink for Aho-Corasick multi-pattern mode.
///
/// Collects all pattern match positions on each matched line for highlighting.
struct AhoCorasickSink<'a> {
    state: SinkState<'a>,
    ac: &'a AhoCorasick,
}

impl Sink for AhoCorasickSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        let (line, display) = prepare_line(searcher, mat);
        let offsets = self
            .ac
            .find_iter(display)
            .map(|m| (m.start() as u32, m.end() as u32))
            .collect();
        Ok(self.state.push_match(mat, line, display, offsets, None))
    }
}

pub(crate) fn multi_grep_search<'a>(
    ctx: GrepContext<'a, '_>,
    patterns: &[&str],
    constraints: &[fff_query_parser::Constraint<'_>],
    options: &GrepSearchOptions,
) -> GrepResult<'a> {
    let files = ctx.picker.get_files();
    let total_files = ctx.picker.live_file_count();

    if patterns.is_empty() || patterns.iter().all(|p| p.is_empty()) {
        return GrepResult::empty(total_files, total_files);
    }

    let bigram_candidates = literal_candidates(ctx.picker.bigram_index(), ctx.overlay, patterns);
    let base_file_count = bigram_boundary(ctx.overlay, files.len());

    // Constraints are separate from patterns, so a miss must not broaden the search.
    let (mut files_to_search, filtered_file_count) = prefilter_files(
        files,
        constraints,
        bigram_candidates.as_deref(),
        base_file_count,
        options,
        ctx.arenas,
    );

    if files_to_search.is_empty() {
        return GrepResult::empty(total_files, filtered_file_count);
    }

    let casing = options.effective_casing();
    let case_insensitive = patterns.iter().all(|p| casing.is_insensitive_for(p));

    let ac = aho_corasick::AhoCorasickBuilder::new()
        .ascii_case_insensitive(case_insensitive)
        .build(patterns)
        .expect("Aho-Corasick build should not fail for literal patterns");

    let searcher = SearcherBuilder::new().line_number(true).build();

    let ac_matcher = AhoCorasickMatcher { ac: &ac };
    perform_grep(
        &mut files_to_search,
        options,
        ctx,
        filtered_file_count,
        FileSearch::WholeFile,
        |file, file_bytes| {
            let state = SinkState::new(file, options, options.after_context);
            let mut sink = AhoCorasickSink { state, ac: &ac };

            if let Err(e) = searcher.search_slice(&ac_matcher, file_bytes, &mut sink) {
                tracing::error!(error = %e, "Grep (aho-corasick multi) search failed");
            }

            sink.state.matches
        },
    )
}
