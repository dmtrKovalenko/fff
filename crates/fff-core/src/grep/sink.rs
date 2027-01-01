use super::types::{GrepMatch, GrepSearchOptions};
use bstr::ByteSlice;
use fff_grep::{Searcher, SinkMatch};
use smallvec::SmallVec;

/// Maximum bytes of a matched line to keep for display. Prevents minified
/// JS or huge single-line files from blowing up memory.
pub(super) const MAX_LINE_DISPLAY_LEN: usize = 512;

#[inline]
pub(super) fn prepare_line<'a>(searcher: &Searcher, mat: &SinkMatch<'a>) -> (&'a [u8], &'a [u8]) {
    debug_assert_eq!(
        searcher.line_terminator(),
        fff_grep::LineTerminator::byte(b'\n'),
        "sink helpers assume \\n line terminators (see module invariant)"
    );
    let line = strip_line_terminators(mat.bytes());
    (line, truncate_display_bytes(line))
}

#[inline]
pub(super) fn strip_line_terminators(mut bytes: &[u8]) -> &[u8] {
    while let [rest @ .., b'\n' | b'\r'] = bytes {
        bytes = rest;
    }
    bytes
}

pub(super) struct SinkState<'a> {
    file: &'a crate::types::FileItem,
    options: &'a GrepSearchOptions,
    after_context: usize,
    pub(super) matches: Vec<GrepMatch>,
}

impl<'a> SinkState<'a> {
    pub(super) fn new(
        file: &'a crate::types::FileItem,
        options: &'a GrepSearchOptions,
        after_context: usize,
    ) -> Self {
        Self {
            file,
            options,
            after_context,
            matches: Vec::new(),
        }
    }

    #[inline]
    pub(super) fn push_match(
        &mut self,
        mat: &SinkMatch<'_>,
        line: &[u8],
        display: &[u8],
        match_byte_offsets: SmallVec<[(u32, u32); 4]>,
        extra_after: Option<&[u8]>,
    ) -> bool {
        let Some(is_definition) = self.options.classify_definitions.classify_match(
            self.file,
            line,
            &match_byte_offsets,
            false,
        ) else {
            return true;
        };
        let (context_before, context_after) = self.extract_context(mat, extra_after);
        self.matches.push(GrepMatch {
            file_index: 0,
            line_number: mat.line_number().unwrap_or(0),
            col: match_byte_offsets.first().map_or(0, |span| span.0 as usize),
            byte_offset: mat.absolute_byte_offset(),
            line_content: display_text(display),
            match_byte_offsets,
            fuzzy_score: None,
            is_definition,
            context_before,
            context_after,
        });
        let max_matches = self.options.max_matches_per_file;
        max_matches == 0 || self.matches.len() < max_matches
    }

    fn extract_context(
        &self,
        mat: &SinkMatch<'_>,
        extra_after: Option<&[u8]>,
    ) -> (Vec<String>, Vec<String>) {
        let before_count = self.options.before_context;
        if before_count == 0 && self.after_context == 0 && extra_after.is_none() {
            return Default::default();
        }
        let buffer = mat.buffer();
        let range = mat.bytes_range_in_buffer();
        // Most requests need only one or two lines. Bound the reservation even for unlimited context.
        let context = |lines: usize, bytes: usize| Vec::with_capacity(lines.min(bytes).min(8));
        let previous = &buffer[..range.start];
        let following = &buffer[range.end..];
        let mut before = context(before_count, previous.len());
        let mut after = context(self.after_context, following.len());
        for line in previous.lines_with_terminator().rev().take(before_count) {
            before.push(context_line(line));
        }
        before.reverse();

        if let Some(extra) = extra_after {
            after.extend(
                extra
                    .split(|&b| b == b'\n')
                    .map(|line| display_text(strip_line_terminators(line))),
            );
        }
        for line in following.lines_with_terminator().take(self.after_context) {
            after.push(context_line(line));
        }
        (before, after)
    }
}

fn context_line(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    display_text(truncate_display_bytes(line))
}

#[inline]
pub(super) fn truncate_display_bytes(bytes: &[u8]) -> &[u8] {
    let Some(prefix) = bytes.get(..=MAX_LINE_DISPLAY_LEN) else {
        return bytes;
    };
    // UTF-8 continuation bytes start with the bits 10.
    let end = prefix.iter().rposition(|b| b & 0xc0 != 0x80).unwrap_or(0);
    &bytes[..end]
}

#[inline]
pub(super) fn display_text(line: &[u8]) -> String {
    match str::from_utf8(line) {
        Ok(text) => text.to_owned(),
        Err(_) => String::from_utf8_lossy(line).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_never_splits_a_code_point_at_the_byte_limit() {
        for ch in ['x', '¿', '€', '🦀'] {
            for available in 0..=ch.len_utf8() {
                let prefix = "a".repeat(MAX_LINE_DISPLAY_LEN - available);
                let line = format!("{prefix}{ch}");
                let expected = if available < ch.len_utf8() {
                    &prefix
                } else {
                    &line
                };
                assert_eq!(truncate_display_bytes(line.as_bytes()), expected.as_bytes());
                assert_eq!(context_line(format!("{line}\r").as_bytes()), *expected);
            }
        }
        let invalid = [0x80; MAX_LINE_DISPLAY_LEN + 1];
        let exact = &invalid[..MAX_LINE_DISPLAY_LEN];
        assert_eq!(truncate_display_bytes(exact), exact);
        assert!(truncate_display_bytes(&invalid).is_empty());
        assert_eq!(context_line(b"a\xff\r"), "a\u{fffd}");
    }

    #[test]
    fn strip_terminators_preserves_interior_line_breaks() {
        assert_eq!(context_line(b"end\r\r\n"), "end\r");
        assert_eq!(context_line(b"end\r"), "end");
        assert!(strip_line_terminators(b"").is_empty());
        assert!(strip_line_terminators(b"\r\n\n").is_empty());
        assert_eq!(strip_line_terminators(b"a\rb\nc\r\n"), b"a\rb\nc");
    }
}
