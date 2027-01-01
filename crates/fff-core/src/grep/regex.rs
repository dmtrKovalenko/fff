use super::sink::{SinkState, prepare_line, strip_line_terminators};
use super::types::Casing;
use fff_grep::{
    Searcher, Sink, SinkMatch,
    matcher::{Match, Matcher, NoError},
};
use regex_syntax::hir::{Class, Hir, HirKind, Look};

pub fn has_regex_metacharacters(text: &str) -> bool {
    text.chars().any(regex_syntax::is_meta_character)
}

pub(super) fn literal_body(pattern: &str) -> Option<&str> {
    // Line anchors and word boundaries depend only on the complete line.
    let text = pattern.strip_prefix('^').unwrap_or(pattern);
    let text = text.strip_suffix('$').unwrap_or(text);
    let text = text.strip_prefix(r"\b").unwrap_or(text);
    let text = text.strip_suffix(r"\b").unwrap_or(text);
    (!text.is_empty() && !has_regex_metacharacters(text)).then_some(text)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope {
    Lines,
    FirstLine,
    WholeFile,
}

pub(super) struct RequiredText {
    pub(super) first: Vec<u8>,
    pub(super) second: Vec<u8>,
    pub(super) scope: Scope,
}

pub(super) fn required_text(pattern: &str, insensitive: bool) -> Option<RequiredText> {
    let hir = regex_syntax::ParserBuilder::new()
        .unicode(false)
        .utf8(false)
        .multi_line(true)
        .case_insensitive(insensitive)
        .build()
        .parse(pattern)
        .ok()?;
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };

    // A direct literal in a concatenation is mandatory even when the whole file is needed.
    let mut first = None;
    let mut word = Vec::new();
    for part in parts {
        if let HirKind::Literal(lit) = part.kind() {
            word.extend_from_slice(&lit.0);
        } else if insensitive
            && let HirKind::Class(Class::Bytes(set)) = part.kind()
            && let [upper, lower] = set.ranges()
            && upper.start() == upper.end()
            && lower.start() == lower.end()
            && upper.start().eq_ignore_ascii_case(&lower.start())
        {
            // The parser represents a case-insensitive ASCII letter as a pair like [Aa].
            word.push(lower.start());
        } else if word.len() >= 3 {
            if first.is_some() {
                break;
            }
            first = Some(std::mem::take(&mut word));
        } else {
            word.clear();
        }
    }
    let (mut first, mut second) = match first {
        Some(first) => (first, word),
        None => (word, Vec::new()),
    };
    if insensitive {
        first.make_ascii_lowercase();
    }
    // Folding the second literal can only admit more candidates.
    second.make_ascii_lowercase();
    if first.len() < 3 {
        return None;
    }
    let anchored = hir.properties().look_set_prefix().contains(Look::Start);
    // With no assertions, surrounding lines cannot affect a hit. The non-multiline
    // matcher retries each line separately when a class consumes a newline.
    let scope = if hir.properties().look_set().is_empty() && !first.contains(&b'\n') {
        Scope::Lines
    } else if !line_local(&hir, anchored) {
        Scope::WholeFile
    } else if anchored {
        Scope::FirstLine
    } else {
        Scope::Lines
    };
    Some(RequiredText {
        first,
        second,
        scope,
    })
}

fn line_local(hir: &Hir, anchored: bool) -> bool {
    match hir.kind() {
        HirKind::Look(Look::Start) => anchored,
        HirKind::Look(Look::End) => false,
        HirKind::Literal(lit) => !lit.0.contains(&b'\n'),
        HirKind::Class(Class::Bytes(set)) => {
            !set.iter().any(|r| (r.start()..=r.end()).contains(&b'\n'))
        }
        HirKind::Class(Class::Unicode(set)) => {
            !set.iter().any(|r| (r.start()..=r.end()).contains(&'\n'))
        }
        other => other.subs().iter().all(|h| line_local(h, anchored)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_body_accepts_only_plain_text_and_line_local_wrappers() {
        for pattern in ["fn", "^fn", "fn$", r"\bfn\b", r"^\bfn\b$"] {
            assert_eq!(literal_body(pattern), Some("fn"), "{pattern}");
        }
        assert_eq!(literal_body("^café au lait$"), Some("café au lait"));
        for pattern in [
            "", "^$", r"\b", "a.*b", "(a|b)", r"foo\$", r"\Afn", r"ab\bcd",
        ] {
            assert_eq!(literal_body(pattern), None, "{pattern}");
        }
    }

    #[test]
    fn required_text_needs_three_consecutive_bytes() {
        for insensitive in [false, true] {
            for short in [".*ab", "ab.*cd", "a[b-z]c"] {
                assert!(required_text(short, insensitive).is_none(), "{short}");
            }
            let text = required_text(".*AbC", insensitive).unwrap();
            assert_eq!(text.first, if insensitive { b"abc" } else { b"AbC" });
            assert!(text.second.is_empty());
        }
    }

    #[test]
    fn required_text_distinguishes_lines_from_whole_files() {
        for pattern in [
            r"\AController[12]",
            r"Controller[12]\z",
            r"(?-m)^Controller",
            r"Controller\x0a",
            r"Controller|Other",
        ] {
            assert!(
                required_text(pattern, false).is_none_or(|text| text.scope != Scope::Lines),
                "{pattern}"
            );
        }
        for (pattern, insensitive, literal, scope) in [
            (r"^Controller[12]$", false, "Controller", Scope::Lines),
            (r"contr[a-z]+ler", true, "contr", Scope::Lines),
            (r"\AController[12]", false, "Controller", Scope::FirstLine),
            (r"(?-m)^Controller.*", false, "Controller", Scope::FirstLine),
            (r"\AController[12]\z", false, "Controller", Scope::WholeFile),
            (r"\AController\s+", false, "Controller", Scope::WholeFile),
            (r"controller(?s:.)", true, "controller", Scope::Lines),
            (r"Controller\s+", false, "Controller", Scope::Lines),
            (r"Controller[^.]+", false, "Controller", Scope::Lines),
            (r"Controller(?u:\s)", false, "Controller", Scope::Lines),
            (r"^Controller(?u:\w)", false, "Controller", Scope::Lines),
            (r"^Controller(?u:\s)", false, "Controller", Scope::WholeFile),
            (r"^Controller\s+", false, "Controller", Scope::WholeFile),
        ] {
            assert_eq!(
                required_text(pattern, insensitive).map(|t| (t.first, t.scope)),
                Some((literal.as_bytes().to_vec(), scope))
            );
        }
        assert!(required_text("Controller|Other", false).is_none());
        for insensitive in [false, true] {
            let text = required_text("export.*Class(?:ish)?", insensitive).unwrap();
            assert_eq!(text.first, b"export");
            assert_eq!(text.second, b"class");
            assert_eq!(text.scope, Scope::Lines);
        }
    }

    #[test]
    fn whitespace_classes_do_not_consume_previous_lines() {
        let source = b"\n\n    def example():\n";
        let regex = build_regex(r"^\s*def example", Casing::Sensitive).unwrap();
        let matcher = RegexMatcher {
            regex: &regex,
            is_multiline: false,
        };
        assert_eq!(
            matcher.line_terminator(),
            Some(fff_grep::LineTerminator::byte(b'\n'))
        );
        let found = matcher.find(source).unwrap().unwrap();
        assert_eq!(found.start(), 2);
        assert_eq!(&source[found.start()..found.end()], b"    def example");
        let multiline = RegexMatcher {
            regex: &regex,
            is_multiline: true,
        };
        assert!(multiline.line_terminator().is_none());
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
