use super::types::{GrepMatch, GrepSearchOptions};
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
pub(super) fn strip_line_terminators(bytes: &[u8]) -> &[u8] {
    let mut len = bytes.len();
    while len > 0 && matches!(bytes[len - 1], b'\n' | b'\r') {
        len -= 1;
    }
    &bytes[..len]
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
        if self.options.before_context == 0 && self.after_context == 0 && extra_after.is_none() {
            return Default::default();
        }
        let buffer = mat.buffer();
        let range = mat.bytes_range_in_buffer();
        // Most requests need only one or two lines. Bound the reservation even for unlimited context.
        let context = |lines: usize, bytes: usize| Vec::with_capacity(lines.min(bytes).min(8));
        let mut before = context(self.options.before_context, range.start);
        let mut after = context(self.after_context, buffer.len() - range.end);

        let mut start = range.start;
        for _ in 0..self.options.before_context {
            if start == 0 {
                break;
            }
            let end = start - 1;
            start = memchr::memrchr(b'\n', &buffer[..end]).map_or(0, |pos| pos + 1);
            before.push(context_line(&buffer[start..end]));
        }
        before.reverse();

        if let Some(extra) = extra_after {
            after.extend(
                extra
                    .split(|&b| b == b'\n')
                    .map(|line| display_text(strip_line_terminators(line))),
            );
        }
        let mut start = range.end;
        for _ in 0..self.after_context {
            if start >= buffer.len() {
                break;
            }
            let end =
                memchr::memchr(b'\n', &buffer[start..]).map_or(buffer.len(), |pos| start + pos);
            after.push(context_line(&buffer[start..end]));
            start = end + 1;
        }
        (before, after)
    }
}

fn context_line(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    display_text(truncate_display_bytes(line))
}

/// Truncate a byte slice for display, respecting UTF-8 char boundaries.
#[inline]
pub(super) fn truncate_display_bytes(bytes: &[u8]) -> &[u8] {
    if bytes.len() <= MAX_LINE_DISPLAY_LEN {
        bytes
    } else {
        let mut end = MAX_LINE_DISPLAY_LEN;
        while end > 0 && !is_utf8_char_boundary(bytes[end]) {
            end -= 1;
        }
        &bytes[..end]
    }
}

// copied from the rust u8 private method
#[inline]
const fn is_utf8_char_boundary(b: u8) -> bool {
    (b as i8) >= -0x40
}

#[inline]
pub(super) fn display_text(line: &[u8]) -> String {
    match str::from_utf8(line) {
        Ok(text) => text.to_owned(),
        Err(_) => String::from_utf8_lossy(line).into_owned(),
    }
}
