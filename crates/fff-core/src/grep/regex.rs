use super::sink::{SinkState, prepare_line, strip_line_terminators};
use super::types::Casing;
use fff_grep::{
    Searcher, Sink, SinkMatch,
    matcher::{Match, Matcher, NoError},
};

pub fn has_regex_metacharacters(text: &str) -> bool {
    regex::escape(text) != text
}

pub(super) fn build_regex(pattern: &str, casing: Casing) -> Result<regex::bytes::Regex, String> {
    if pattern.is_empty() {
        return Err("empty pattern".to_string());
    }

    let regex_pattern = if pattern.contains("\\n") {
        pattern.replace("\\n", "\n")
    } else {
        pattern.to_string()
    };

    let case_insensitive = casing.is_insensitive_for(pattern);

    regex::bytes::RegexBuilder::new(&regex_pattern)
        .case_insensitive(case_insensitive)
        .multi_line(true)
        .unicode(false)
        .build()
        .map_err(|e| e.to_string())
}

pub(super) struct RegexMatcher<'r> {
    pub(super) regex: &'r regex::bytes::Regex,
    pub(super) is_multiline: bool,
}

impl Matcher for RegexMatcher<'_> {
    type Error = NoError;

    #[inline]
    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, NoError> {
        let Some(m) = self.regex.find_at(haystack, at) else {
            return Ok(None);
        };
        if self.is_multiline || memchr::memchr(b'\n', &haystack[m.start()..m.end()]).is_none() {
            return Ok(Some(Match::new(m.start(), m.end())));
        }
        let mut at = at;
        // After a cross-line match, scan each line once instead of retrying the whole suffix.
        for newline in memchr::memchr_iter(b'\n', &haystack[m.start()..]) {
            let end = m.start() + newline;
            if let Some(line_match) = self.regex.find_at(&haystack[..end], at) {
                return Ok(Some(Match::new(line_match.start(), line_match.end())));
            }
            at = end + 1;
        }
        Ok(self
            .regex
            .find_at(haystack, at)
            .map(|m| Match::new(m.start(), m.end())))
    }

    #[inline]
    fn line_terminator(&self) -> Option<fff_grep::LineTerminator> {
        if self.is_multiline {
            None
        } else {
            Some(fff_grep::LineTerminator::byte(b'\n'))
        }
    }
}

pub(super) struct RegexSink<'r> {
    pub(super) state: SinkState<'r>,
    pub(super) re: &'r regex::bytes::Regex,
}

impl Sink for RegexSink<'_> {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        searcher: &Searcher,
        sink_match: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let (line, display) = prepare_line(searcher, sink_match);
        // Multiline regex matches show one line followed by the rest as context.
        let (line, first, extra) = match memchr::memchr(b'\n', display) {
            Some(pos) => {
                let first = strip_line_terminators(&display[..pos]);
                (first, first, Some(&display[pos + 1..]))
            }
            None => (line, strip_line_terminators(display), None),
        };
        let offsets = self
            .re
            .find_iter(display)
            .take_while(|m| m.start() < first.len())
            .map(|m| (m.start() as u32, m.end().min(first.len()) as u32))
            .collect();
        Ok(self
            .state
            .push_match(sink_match, line, first, offsets, extra))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_classes_do_not_consume_previous_lines() {
        let source = b"\n\n    def example():\n";
        let regex = build_regex(r"^\s*def example", Casing::Sensitive).unwrap();
        let matcher = RegexMatcher {
            regex: &regex,
            is_multiline: false,
        };
        let found = matcher.find(source).unwrap().unwrap();
        assert_eq!(found.start(), 2);
        assert_eq!(&source[found.start()..found.end()], b"    def example");
        let multiline = RegexMatcher {
            regex: &regex,
            is_multiline: true,
        };
        assert_eq!(multiline.find(source).unwrap().unwrap().start(), 0);
    }

    #[test]
    fn line_bounded_regex_stays_linear_when_matches_cross_lines() {
        let mut source = b"import a\n".repeat(20_000);
        source.extend_from_slice(b"import b;\nimport c\n");
        let regex = build_regex(r"import[^;]*;", Casing::Sensitive).unwrap();
        let matcher = RegexMatcher {
            regex: &regex,
            is_multiline: false,
        };
        let started = std::time::Instant::now();
        let found = matcher.find(&source).unwrap().unwrap();
        assert_eq!(&source[found.start()..found.end()], b"import b;");
        assert!(matcher.find_at(&source, found.end()).unwrap().is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn line_bounded_regex_retains_shorter_alternatives() {
        let source = b"foo\nbar\n";
        let regex = build_regex(r"foo\s+bar|foo$", Casing::Sensitive).unwrap();
        let matcher = RegexMatcher {
            regex: &regex,
            is_multiline: false,
        };
        let found = matcher.find(source).unwrap().unwrap();
        assert_eq!(&source[found.start()..found.end()], b"foo");
    }

    #[test]
    fn line_bounded_regex_finds_alternatives_inside_a_cross_line_match() {
        let source = b"start\nNeedle\nend\n";
        let regex = build_regex(r"start[\s\S]*end|Needle", Casing::Sensitive).unwrap();
        let matcher = RegexMatcher {
            regex: &regex,
            is_multiline: false,
        };
        let found = matcher.find(source).unwrap().unwrap();
        assert_eq!(found.start(), 6);
        assert_eq!(&source[found.start()..found.end()], b"Needle");
    }

    #[test]
    fn line_bounded_regex_handles_long_blank_runs_and_unterminated_lines() {
        let mut source = vec![b'\n'; 80_000];
        source.extend_from_slice(b"    def example():");
        let regex = build_regex(r"^\s*def example", Casing::Sensitive).unwrap();
        let matcher = RegexMatcher {
            regex: &regex,
            is_multiline: false,
        };
        let found = matcher.find(&source).unwrap().unwrap();
        assert_eq!(found.start(), 80_000);
        assert_eq!(&source[found.start()..found.end()], b"    def example");
    }
}
