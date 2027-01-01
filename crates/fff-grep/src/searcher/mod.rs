use crate::{LineTerminator, Match, Matcher, Sink, SinkError, SinkFinish, SinkMatch, lines};

/// A builder for configuring a searcher.
#[derive(Clone, Debug, Default)]
pub struct SearcherBuilder {
    searcher: Searcher,
}

impl SearcherBuilder {
    /// Create a new searcher builder with a default configuration.
    pub fn new() -> SearcherBuilder {
        Self::default()
    }

    /// Build a searcher.
    pub fn build(&self) -> Searcher {
        self.searcher.clone()
    }

    /// Whether to count and include line numbers with matching lines.
    pub fn line_number(&mut self, yes: bool) -> &mut SearcherBuilder {
        self.searcher.line_number = yes;
        self
    }

    /// Whether to enable multi line search or not.
    pub fn multi_line(&mut self, yes: bool) -> &mut SearcherBuilder {
        self.searcher.multi_line = yes;
        self
    }
}

/// A searcher executes searches over a haystack and writes results to a caller
/// provided sink.
#[derive(Clone, Debug)]
pub struct Searcher {
    line_number: bool,
    multi_line: bool,
}

impl Default for Searcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Searcher {
    /// Create a new searcher with a default configuration.
    pub fn new() -> Searcher {
        Self {
            line_number: true,
            multi_line: false,
        }
    }

    /// Returns the line terminator used by this searcher.
    #[inline]
    pub fn line_terminator(&self) -> LineTerminator {
        LineTerminator::default()
    }

    /// Returns true if and only if this searcher is configured to count line numbers.
    #[inline]
    pub fn line_number(&self) -> bool {
        self.line_number
    }

    /// Returns true if and only if this searcher is configured to perform multi line search.
    #[inline]
    pub fn multi_line(&self) -> bool {
        self.multi_line
    }

    /// Returns true if this searcher will use a multi-line strategy for the matcher.
    pub fn multi_line_with_matcher<M: Matcher>(&self, matcher: M) -> bool {
        self.multi_line && matcher.line_terminator() != Some(self.line_terminator())
    }

    /// Execute a search over the given slice and write the results to the given sink.
    pub fn search_slice<M: Matcher, S: Sink>(
        &self,
        matcher: M,
        slice: &[u8],
        mut write_to: S,
    ) -> Result<(), S::Error> {
        let term = self.line_terminator();
        let matcher_term = matcher.line_terminator();
        if let Some(other) = matcher_term
            && other != term
        {
            return Err(S::Error::error_message(format_args!(
                "grep config error: mismatched line terminators, matcher has {other:?} but searcher has {term:?}"
            )));
        }
        if write_to.begin(self)? {
            let mut counted = 0;
            let mut number = self.line_number.then_some(1);
            let report = |line: Match| {
                if let Some(n) = &mut number {
                    *n += lines::count(&slice[counted..line.start()], term.as_byte());
                    counted = line.start();
                }
                write_to.matched(
                    self,
                    &SinkMatch {
                        bytes: &slice[line],
                        absolute_byte_offset: line.start() as u64,
                        line_number: number,
                        buffer: slice,
                        bytes_range_in_buffer: line.start()..line.end(),
                    },
                )
            };
            let multi = self.multi_line && matcher_term.is_none();
            search(&matcher, slice, term.as_byte(), multi, report)?;
        }
        write_to.finish(
            self,
            &SinkFinish {
                byte_count: slice.len() as u64,
            },
        )
    }
}

fn search<M: Matcher, E: SinkError>(
    matcher: &M,
    buf: &[u8],
    term: u8,
    multi: bool,
    mut report: impl FnMut(Match) -> Result<bool, E>,
) -> Result<(), E> {
    let mut pos = 0;
    let mut pending: Option<Match> = None;
    while pos < buf.len() {
        let Some(hit) = matcher.find(&buf[pos..]).map_err(E::error_message)? else {
            break;
        };
        if !multi {
            let line = lines::locate(buf, term, Match::zero(pos + hit.start()));
            if line.is_empty() || !report(line)? {
                return Ok(());
            }
            pos = line.end();
            continue;
        }

        let hit = hit.offset(pos);
        pos = hit.end() + usize::from(hit.is_empty());
        let line = lines::locate(buf, term, hit);
        // Hold the last line until we know whether the next match touches it.
        if let Some(prev) = pending.replace(line) {
            if prev.end() >= line.start() {
                pending = Some(prev.with_end(line.end()));
            } else if !report(prev)? {
                return Ok(());
            }
        }
    }
    if let Some(line) = pending
        && !line.is_empty()
    {
        report(line)?;
    }
    Ok(())
}
