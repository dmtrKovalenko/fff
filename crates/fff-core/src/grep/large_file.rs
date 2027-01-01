use super::grep::NeedleFinder;
use super::regex::Scope;
use super::types::{Casing, GrepMatch, GrepMode, GrepSearchOptions};
use crate::simd_string_utils::memmem;
use crate::types::{ContentCacheBudget, FileItem, Stamp};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, OnceLock};

const MIN_SIZE: u64 = 128;
const WINDOW: usize = 96 * 1024;
const WIDE: usize = 256 * 1024;
const ALIGN: usize = 64;
const MAX_NEEDLE: usize = 256;
const MAX_LINES: usize = 2048;
const MAX_BYTES: usize = 1024 * 1024;

mod lines;
pub(crate) use lines::CachedLines;
use lines::Lines;

pub(crate) struct LiteralFilter<'a> {
    finder: &'a NeedleFinder<'a>,
    second: Option<memmem::Finder<'a>>,
    // None can only rule out files. Zero collects every candidate line.
    limit: Option<usize>,
    pub(crate) context: usize,
    first_line: bool,
    missing: OnceLock<Arc<lines::LineMatches>>,
    plain: bool,
    pub(crate) whole_file_limit: u64,
}

impl<'a> LiteralFilter<'a> {
    pub(super) fn new(
        finder: &'a NeedleFinder<'a>,
        options: &GrepSearchOptions,
        scope: Scope,
        second: &'a [u8],
        indexed: bool,
    ) -> Self {
        let context = options.before_context.max(options.after_context);
        let limit = (scope == Scope::Lines
            && !finder.needle().contains(&b'\n')
            && context <= MAX_LINES / 2)
            .then_some(options.max_matches_per_file);
        // For a regex like export.*class both literals have to occur on the same line.
        let second = (limit.is_some()
            && (3..=MAX_NEEDLE).contains(&second.len())
            && !second.contains(&b'\n'))
        .then(|| memmem::Finder::new(second));
        Self {
            finder,
            second,
            limit,
            context,
            first_line: scope == Scope::FirstLine,
            missing: OnceLock::new(),
            plain: limit.is_some()
                && context == 0
                && options.mode == GrepMode::PlainText
                && !options.classify_definitions.is_enabled(),
            whole_file_limit: match (limit, context, options.mode) {
                (None, _, _) => 0,
                (_, 1.., GrepMode::Regex) if indexed => 0,
                (_, 1.., _) => 16 * 1024,
                // Indexed regexes can reuse whole candidates up to their share of the cache.
                (_, _, GrepMode::Regex) if indexed => u64::MAX,
                (_, _, GrepMode::Regex) => 8 * 1024,
                _ => 0,
            },
        }
    }

    pub(crate) fn search_large(
        &self,
        budget: &ContentCacheBudget,
        file: &File,
        item: &FileItem,
        buf: &mut Vec<u8>,
        search: &mut impl FnMut(&[u8]) -> Vec<GrepMatch>,
    ) -> Option<Vec<GrepMatch>> {
        if item.size < MIN_SIZE || (budget.max_files == 0 && item.size <= WINDOW as u64) {
            return None;
        }
        let stamp = Stamp::for_file(file, item.size)?;
        if self.first_line {
            // After a hit the searcher restarts on the next line. Only shortcut a miss.
            let size = if item.size > MAX_BYTES as u64 {
                8 * 1024
            } else {
                item.size.min(2 * 1024) as usize
            };
            let mut reader = Windows::new(file, buf, size)?;
            let prefix = reader.read(0, size)?;
            let first = &prefix[..=memchr::memchr(b'\n', prefix)?];
            if self.finder.find(first).is_some() || Stamp::for_file(file, item.size) != Some(stamp)
            {
                return None;
            }
            if budget.max_files > 0 {
                item.cache_lines(budget, stamp, CachedLines::FirstLine(first.into()));
            }
            return Some(Vec::new());
        }
        if item.size > MAX_BYTES as u64
            && let Some(line) = self.single_long_line(file, item.size, buf)
        {
            let hits = line.search(self, search)?;
            if Stamp::for_file(file, item.size) != Some(stamp) {
                return None;
            }
            item.cache_lines(budget, stamp, line);
            return Some(hits);
        }
        let mut limit = self.limit;
        let (lines, matches) = loop {
            let lines = self.finder.scan(
                file,
                item.size,
                buf,
                limit,
                self.context,
                self.second.as_ref(),
            )?;
            if let Some(hits) = lines.run(self, search) {
                break (lines, hits);
            }
            // Allow for a few rejected candidates before trying the full window.
            let cap = limit?;
            if lines.complete || !(1..MAX_LINES).contains(&cap) {
                return None;
            }
            limit = Some(if limit == self.limit {
                (cap + 64).min(MAX_LINES)
            } else {
                MAX_LINES
            });
        };
        // This also checks for growth after the last window, including capped searches.
        if Stamp::for_file(file, item.size) != Some(stamp) {
            return None;
        }
        // When every line matched, the original bytes work for any query without a position table.
        if lines.bytes.len() as u64 == item.size {
            item.cache_bytes(budget, Some(stamp), || lines.bytes.into_boxed_slice());
        } else if self.finder.needle().len() <= MAX_NEEDLE
            && lines.bytes.len() as u64 <= budget.max_bytes
            && budget.max_files > 0
        {
            item.cache_lines(budget, stamp, CachedLines::new(self, lines));
        }
        Some(matches)
    }

    // A minified file can be one very long line. Keep its display prefix
    // and a real matching substring, without reading the entire file into RAM.
    fn single_long_line(&self, file: &File, size: u64, buf: &mut Vec<u8>) -> Option<CachedLines> {
        use super::sink::MAX_LINE_DISPLAY_LEN;
        let len = self.finder.needle().len();
        if !self.plain || !(1..=MAX_NEEDLE).contains(&len) {
            return None;
        }
        let mut prefix = [0; MAX_LINE_DISPLAY_LEN + 1];
        file.read_exact_at(&mut prefix, 0).ok()?;
        // A trailing run of CRs could change where the display ends.
        if prefix.contains(&b'\n') || prefix[MAX_LINE_DISPLAY_LEN] == b'\r' {
            return None;
        }
        let mut sample = None;
        let mut reader = Windows::new(file, buf, WINDOW)?;
        let stride = Windows::stride(WINDOW, len);
        for offset in (0..size).step_by(stride) {
            let left = size - offset;
            let last = left <= WINDOW as u64;
            let bytes = reader.read(offset, left.min(WINDOW as u64) as usize)?;
            // A single pass can rule out both a newline and any literal start.
            if !last
                && sample.is_none()
                && let NeedleFinder::CaseSensitive(word) = self.finder
                && memchr::memchr2(b'\n', word.needle()[0], bytes).is_none()
            {
                continue;
            }
            // The final byte may terminate the line.
            if memchr::memchr(b'\n', &bytes[..bytes.len() - usize::from(last)]).is_some() {
                return None;
            }
            if sample.is_none()
                && let Some(at) = self.finder.find_in_window(bytes)
            {
                let data = [&prefix[..], &bytes[at..at + len]].concat();
                sample = Some(CachedLines::SingleLine(data.into_boxed_slice()));
            }
            if last {
                break;
            }
        }
        Some(sample.unwrap_or_else(|| CachedLines::new(self, Lines::default())))
    }
}

impl NeedleFinder<'_> {
    // Collect both cases for smart-case edits. The original matcher still checks the spelling.
    pub(super) fn smart_case_needle(
        &self,
        options: &GrepSearchOptions,
        budget: &ContentCacheBudget,
    ) -> Option<Vec<u8>> {
        let Self::CaseSensitive(finder) = self else {
            return None;
        };
        (budget.max_files > 0
            && options.mode == GrepMode::PlainText
            && options.effective_casing() == Casing::Smart
            && (3..=MAX_NEEDLE).contains(&finder.needle().len()))
        .then(|| finder.needle().to_ascii_lowercase())
    }

    fn scan(
        &self,
        file: &File,
        size: u64,
        buf: &mut Vec<u8>,
        limit: Option<usize>,
        context: usize,
        second: Option<&memmem::Finder>,
    ) -> Option<Lines> {
        // Give context searches more room to keep neighbouring lines in the same window.
        let mut window = if context > 0 && limit.is_some() {
            MAX_BYTES
        } else {
            WINDOW
        };
        let needle_len = self.needle().len();
        if needle_len > window / 2 {
            return None;
        }
        // Give very long lines a second chance before falling back to a full read.
        let capacity = if limit.is_some() && size > WIDE as u64 {
            window.max(WIDE)
        } else {
            window
        };
        let mut reader = Windows::new(file, buf, size.min(capacity as u64) as usize)?;
        let mut offset = 0;
        let mut number = 0;
        let mut at_line_start = true;
        let mut lines = Lines::default();
        let mut candidates = 0;
        let mut previous = None;
        loop {
            let left = size - offset;
            let len = left.min(window as u64) as usize;
            debug_assert!(
                previous.is_none_or(|last| (offset, len) > last),
                "read must advance or widen"
            );
            previous = Some((offset, len));
            let bytes = reader.read(offset, len)?;
            // Use complete lines when possible. A needle containing \n still needs the overlap.
            let boundary = if left > window as u64 && limit.is_some() {
                memchr::memrchr(b'\n', bytes).map(|n| n + 1)
            } else {
                None
            };
            if boundary.is_none() && left > window as u64 && window < capacity {
                window = capacity;
                continue;
            }
            let bytes = &bytes[..boundary.unwrap_or(bytes.len())];
            let mut cursor = 0;
            let mut copied = 0;
            while let Some(found) = self.find_in_window(&bytes[cursor..]) {
                let cap = limit?;
                let at = cursor + found;
                let mut start = match memchr::memrchr(b'\n', &bytes[cursor..at]) {
                    Some(n) => cursor + n + 1,
                    None if cursor > 0 || at_line_start => cursor,
                    None => return None,
                };
                let mut end = match memchr::memchr(b'\n', &bytes[at..]) {
                    Some(n) => at + n + 1,
                    None if left <= window as u64 => bytes.len(),
                    None => return None,
                };
                debug_assert!(end > cursor, "each candidate must consume a line");
                cursor = end;
                if second.is_some_and(|word| word.find(&bytes[at..end]).is_none()) {
                    continue;
                }
                if context > 0 {
                    // Merge overlapping regions, but still search every line for further matches.
                    start = memchr::memrchr_iter(b'\n', &bytes[..start])
                        .map(|pos| pos + 1)
                        .chain(at_line_start.then_some(0))
                        .nth(context)
                        .or((offset == 0).then_some(0))?
                        .max(copied);
                    end = match memchr::memchr_iter(b'\n', &bytes[end..]).nth(context - 1) {
                        Some(pos) => end + pos + 1,
                        None if left <= window as u64 => bytes.len(),
                        None => return None,
                    };
                }
                number += count_lines(&bytes[copied..start]);
                number =
                    lines.append(&bytes[start..end], offset + start as u64, number, context)?;
                copied = end;
                candidates += 1;
                if candidates == cap {
                    lines.complete = left <= window as u64 && end == bytes.len();
                    return Some(lines);
                }
                if cursor == bytes.len() {
                    break;
                }
            }
            if left <= window as u64 {
                lines.complete = true;
                return Some(lines);
            }
            at_line_start = boundary.is_some();
            if let Some(end) = boundary {
                number += count_lines(&bytes[copied..end]);
            }
            offset += boundary.unwrap_or(Windows::stride(window, needle_len)) as u64;
        }
    }

    fn find_in_window(&self, bytes: &[u8]) -> Option<usize> {
        // Skip prefixes that lack the rarest byte before checking candidate pairs.
        if let Self::CaseInsensitive(finder) = self
            && bytes.len() >= 16 * 1024
        {
            let start = finder.first_candidate(bytes)?;
            return finder.find(&bytes[start..]).map(|pos| start + pos);
        }
        self.find(bytes)
    }
}

struct Windows<'a> {
    file: &'a File,
    buf: &'a mut [u8],
}

impl<'a> Windows<'a> {
    fn stride(size: usize, needle_len: usize) -> usize {
        // Keep the smallest aligned overlap that covers every boundary match.
        size - needle_len.saturating_sub(1).next_multiple_of(ALIGN)
    }

    fn new(file: &'a File, buf: &'a mut Vec<u8>, size: usize) -> Option<Self> {
        let needed = size + ALIGN - 1;
        if buf.len() < needed {
            buf.try_reserve(needed - buf.len()).ok()?;
            buf.resize(needed, 0);
        }
        let padding = buf.as_ptr().align_offset(ALIGN);
        Some(Self {
            file,
            buf: &mut buf[padding..padding + size],
        })
    }

    fn read(&mut self, offset: u64, len: usize) -> Option<&[u8]> {
        let bytes = &mut self.buf[..len];
        self.file.read_exact_at(bytes, offset).ok()?;
        Some(bytes)
    }
}

#[inline]
fn count_lines(bytes: &[u8]) -> u64 {
    const WIDTH: usize = 128;
    const { assert!(WIDTH <= 256) }
    let (rows, tail) = bytes.as_chunks::<WIDTH>();
    let mut total = u64::from(tail.iter().fold(0u8, |n, &b| n + u8::from(b == b'\n')));
    // Independent byte counters vectorize. Sum every 255 rows so even all-newline input fits.
    for group in rows.chunks(usize::from(u8::MAX)) {
        let mut counts = [0u8; WIDTH];
        for row in group {
            for i in 0..WIDTH {
                counts[i] += u8::from(row[i] == b'\n');
            }
        }
        total += counts.into_iter().map(u64::from).sum::<u64>();
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grep::regex::{RegexMatcher, RegexSink};
    use crate::grep::sink::SinkState;
    use std::sync::atomic::Ordering;

    #[test]
    fn aligned_steps_cover_each_boundary_with_minimal_overlap() {
        for size in [WINDOW, WIDE, MAX_BYTES] {
            for len in 0..=size / 2 {
                let step = Windows::stride(size, len);
                assert!(step > 0 && step.is_multiple_of(ALIGN));
                let required = len.saturating_sub(1);
                assert!((required..required + ALIGN).contains(&(size - step)));
            }
        }
    }

    #[test]
    fn window_reads_use_aligned_storage_and_never_expose_a_short_tail() {
        let file = tempfile::tempfile().unwrap();
        file.write_all_at(b"abcdefgh", 0).unwrap();
        let mut buf = vec![0xff; 32];
        let mut windows = Windows::new(&file, &mut buf, 8).unwrap();
        let full = windows.read(0, 8).unwrap();
        assert_eq!(full, b"abcdefgh");
        assert_eq!(full.as_ptr().align_offset(ALIGN), 0);
        assert!(windows.read(3, 6).is_none());
        assert_eq!(windows.read(3, 5).unwrap(), b"defgh");
    }

    #[test]
    fn single_line_samples_require_an_unambiguous_display_and_an_unchanged_file() {
        let size = MAX_BYTES as u64 + 7;
        let file = tempfile::tempfile().unwrap();
        file.set_len(size).unwrap();
        file.write_all_at(b"ok", 0).unwrap();
        let item = FileItem::new_raw(0, size, 0, None, false);
        let finder = NeedleFinder::new(b"ok", false);
        let make = |options: &GrepSearchOptions| {
            LiteralFilter::new(&finder, options, Scope::Lines, &[], false)
        };
        let options = GrepSearchOptions::default();
        let filter = make(&options);
        let mut buf = Vec::new();
        let budget = ContentCacheBudget::unlimited();
        let re = &regex::bytes::Regex::new("ok").unwrap();
        let matcher = RegexMatcher {
            regex: re,
            is_multiline: false,
        };
        let result = filter.search_large(&budget, &file, &item, &mut buf, &mut |bytes| {
            file.write_all_at(b"!", size).unwrap();
            let mut sink = RegexSink {
                state: SinkState::new(&item, &options, 0),
                re,
            };
            fff_grep::Searcher::new()
                .search_slice(&matcher, bytes, &mut sink)
                .unwrap();
            assert_eq!(sink.state.matches.len(), 1);
            sink.state.matches
        });
        assert!(result.is_none());
        assert_eq!(file.metadata().unwrap().len(), size + 1);
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        file.set_len(size).unwrap();
        for opts in [
            GrepSearchOptions {
                mode: GrepMode::Regex,
                ..Default::default()
            },
            GrepSearchOptions {
                before_context: 1,
                ..Default::default()
            },
            GrepSearchOptions {
                classify_definitions: crate::grep::DefinitionMode::Classify,
                ..Default::default()
            },
        ] {
            assert!(
                make(&opts)
                    .single_long_line(&file, size, &mut buf)
                    .is_none()
            );
        }
        for (len, accepted) in [(1, true), (MAX_NEEDLE, true), (MAX_NEEDLE + 1, false)] {
            let word = vec![b'a'; len];
            let finder = NeedleFinder::new(&word, false);
            let query = LiteralFilter::new(&finder, &options, Scope::Lines, &[], false);
            let cached = query.single_long_line(&file, size, &mut buf);
            assert_eq!(cached.is_some(), accepted);
            if let Some(miss) = cached {
                assert!(
                    miss.search(&query, &mut |_| panic!("unexpected data on a cached miss"))
                        .unwrap()
                        .is_empty()
                );
            }
        }
        for (offset, byte) in [(size - 2, b'\n'), (512, b'\r'), (0, b'\n')] {
            file.write_all_at(&[byte], offset).unwrap();
            assert!(filter.single_long_line(&file, size, &mut buf).is_none());
            file.write_all_at(b"x", offset).unwrap();
        }
    }

    #[test]
    fn shared_empty_results_keep_later_misses_per_file() {
        let options = GrepSearchOptions::default();
        let red = NeedleFinder::new(b"red", true);
        let blue = NeedleFinder::new(b"blue", true);
        let filter = LiteralFilter::new(&red, &options, Scope::Lines, &[], false);
        let next = LiteralFilter::new(&blue, &options, Scope::Lines, &[], false);
        let first = CachedLines::new(&filter, Lines::default());
        let other = CachedLines::new(&filter, Lines::default());
        let (CachedLines::Matching { saved: a, .. }, CachedLines::Matching { saved: b, .. }) =
            (&first, &other)
        else {
            unreachable!()
        };
        assert!(Arc::ptr_eq(a, b));
        assert!(first.remember_miss(&next, b"green"));
        let check = |saved: &CachedLines| saved.search(&next, &mut |_| unreachable!());
        assert!(check(&first).unwrap().is_empty());
        assert!(check(&other).is_none());
        assert!(!other.remember_miss(&next, b"BLUE"));
    }

    #[test]
    fn thresholds_and_cache_policy() {
        let file = tempfile::tempfile().unwrap();
        let options = GrepSearchOptions::default();
        let finder = NeedleFinder::new(b"Word", false);
        let filter = LiteralFilter::new(&finder, &options, Scope::Lines, &[], false);
        let off = ContentCacheBudget::zero();
        let on = ContentCacheBudget::unlimited();
        assert_eq!(finder.smart_case_needle(&options, &off), None);
        assert_eq!(finder.smart_case_needle(&options, &on).unwrap(), b"word");
        for (size, budget, scanned) in [
            (MIN_SIZE - 1, &on, false),
            (MIN_SIZE, &on, true),
            (WINDOW as u64, &off, false),
            (WINDOW as u64 + 1, &off, true),
        ] {
            let item = FileItem::new_raw(0, size, 0, None, false);
            file.set_len(size).unwrap();
            let result = filter.search_large(
                budget,
                &file,
                &item,
                &mut Vec::new(),
                &mut |_| unreachable!(),
            );
            assert_eq!(result.is_some(), scanned);
        }
        assert_eq!(on.cached_count.load(Ordering::Relaxed), 1);
        assert_eq!(off.cached_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn only_short_literals_keep_cached_candidates() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(MIN_SIZE).unwrap();
        let options = GrepSearchOptions::default();
        for (len, cached) in [(MAX_NEEDLE, true), (MAX_NEEDLE + 1, false)] {
            let word = vec![b'X'; len];
            let finder = NeedleFinder::new(&word, false);
            let filter = LiteralFilter::new(&finder, &options, Scope::Lines, &[], false);
            let budget = ContentCacheBudget::unlimited();
            let item = FileItem::new_raw(0, MIN_SIZE, 0, None, false);
            assert_eq!(
                finder.smart_case_needle(&options, &budget).is_some(),
                cached
            );
            let hits = filter.search_large(
                &budget,
                &file,
                &item,
                &mut Vec::new(),
                &mut |_| unreachable!(),
            );
            assert!(hits.unwrap().is_empty());
            assert_eq!(
                budget.cached_count.load(Ordering::Relaxed),
                usize::from(cached)
            );
        }
    }

    #[test]
    fn growth_during_matching_invalidates_the_scan_before_caching() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(MIN_SIZE).unwrap();
        file.write_all_at(b"hit\n", 0).unwrap();
        let item = FileItem::new_raw(0, MIN_SIZE, 0, None, false);
        let finder = NeedleFinder::new(b"hit", false);
        let options = GrepSearchOptions::default();
        let filter = LiteralFilter::new(&finder, &options, Scope::Lines, &[], false);
        let budget = ContentCacheBudget::unlimited();
        let result = filter.search_large(&budget, &file, &item, &mut Vec::new(), &mut |bytes| {
            assert_eq!(bytes, b"hit\n");
            file.write_all_at(b"hit\n", MIN_SIZE).unwrap();
            Vec::new()
        });
        assert!(result.is_none());
        assert_eq!(file.metadata().unwrap().len(), MIN_SIZE + 4);
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn first_line_prefix_stops_at_eof_in_small_files() {
        let file = tempfile::tempfile().unwrap();
        let finder = NeedleFinder::new(b"target", false);
        let options = GrepSearchOptions::default();
        let filter = LiteralFilter::new(&finder, &options, Scope::FirstLine, &[], false);
        for size in [MIN_SIZE, MIN_SIZE + 1, 2047, 2048] {
            file.write_all_at(&vec![b'x'; size as usize], 0).unwrap();
            let item = FileItem::new_raw(0, size, 0, None, false);
            let budget = ContentCacheBudget::unlimited();
            let scan = || {
                filter.search_large(
                    &budget,
                    &file,
                    &item,
                    &mut Vec::new(),
                    &mut |_| unreachable!(),
                )
            };
            assert!(scan().is_none());
            file.write_all_at(b"\n", size - 1).unwrap();
            assert!(scan().unwrap().is_empty());
            assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), size);
        }
    }

    #[test]
    fn partial_lines_at_the_cache_limit_fall_back_to_a_full_read() {
        let size = MAX_BYTES as u64;
        let options = GrepSearchOptions::default();
        let finder = NeedleFinder::new(b"hit", false);
        for (scope, offset, data) in [
            (Scope::FirstLine, 2048, b"\n".as_slice()),
            (Scope::Lines, 0, b"hit"),
        ] {
            let file = tempfile::tempfile().unwrap();
            file.set_len(size).unwrap();
            file.write_all_at(data, offset).unwrap();
            let item = FileItem::new_raw(0, size, 0, None, false);
            let filter = LiteralFilter::new(&finder, &options, scope, &[], false);
            let budget = ContentCacheBudget::unlimited();
            let scan = filter.search_large(
                &budget,
                &file,
                &item,
                &mut Vec::new(),
                &mut |_| unreachable!(),
            );
            assert!(scan.is_none());
            assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn first_line_miss_cannot_rule_out_other_searches() {
        let file = tempfile::tempfile().unwrap();
        let size = WINDOW as u64 + 1;
        file.set_len(size).unwrap();
        file.write_all_at(b"short\nneedle\n", 0).unwrap();
        let item = FileItem::new_raw(0, size, 0, None, false);
        let finder = NeedleFinder::new(b"needle", false);
        let options = GrepSearchOptions::default();
        let anchored = LiteralFilter::new(&finder, &options, Scope::FirstLine, &[], false);
        let unanchored = LiteralFilter::new(&finder, &options, Scope::Lines, &[], false);
        let cached = CachedLines::FirstLine(Box::new(*b"short\n"));
        assert!(
            cached
                .search(&anchored, &mut |_| unreachable!())
                .unwrap()
                .is_empty()
        );
        assert!(
            cached
                .search(&unanchored, &mut |_| unreachable!())
                .is_none()
        );
        let budget = ContentCacheBudget::unlimited();
        let scan = || {
            anchored.search_large(
                &budget,
                &file,
                &item,
                &mut Vec::new(),
                &mut |_| unreachable!(),
            )
        };
        assert!(scan().unwrap().is_empty());
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 6);
        file.write_all_at(b"needle\n", 0).unwrap();
        assert!(scan().is_none());
    }

    #[test]
    fn capped_regex_retries_rejected_candidates_and_restores_offsets() {
        let data = [
            "skipped\nfind 1\n",
            &"find x\nskip\n".repeat(65),
            "find 42\n",
            &"pad\n".repeat(450),
        ]
        .concat();
        let file = tempfile::tempfile().unwrap();
        file.write_all_at(data.as_bytes(), 0).unwrap();
        let size = data.len() as u64;
        let item = FileItem::new_raw(0, size, 0, None, false);
        let options = GrepSearchOptions {
            mode: GrepMode::Regex,
            max_matches_per_file: 2,
            ..Default::default()
        };
        let finder = NeedleFinder::new(b"find", false);
        let filter = LiteralFilter::new(&finder, &options, Scope::Lines, &[], false);
        let re = &regex::bytes::Regex::new("find [0-9]+").unwrap();
        let matcher = RegexMatcher {
            regex: re,
            is_multiline: false,
        };
        let mut sizes = Vec::new();
        let mut exact = |bytes: &[u8]| {
            sizes.push(count_lines(bytes));
            let mut sink = RegexSink {
                state: SinkState::new(&item, &options, 0),
                re,
            };
            fff_grep::Searcher::new()
                .search_slice(&matcher, bytes, &mut sink)
                .unwrap();
            sink.state.matches
        };
        let budget = ContentCacheBudget::unlimited();
        let hits = filter
            .search_large(&budget, &file, &item, &mut Vec::new(), &mut exact)
            .unwrap();
        assert_eq!(sizes, [2, 66, 67]);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line_number, 2);
        assert_eq!(hits[1].line_number, 133);
        assert_eq!(hits[1].byte_offset, data.find("find 42").unwrap() as u64);
        assert_eq!(hits[1].line_content, "find 42");
    }

    #[test]
    fn aligned_overlap_keeps_long_and_multiline_literals() {
        let file = tempfile::tempfile().unwrap();
        let mut buf = Vec::new();
        let size = (WINDOW + WINDOW / 2) as u64;
        file.set_len(size).unwrap();
        for len in [1, 2, 64, 65, 66, 129, 130, 257, WINDOW / 2] {
            let mut word = vec![b'x'; len];
            let zeros = vec![0; len];
            word[len / 2] = b'\n';
            let finder = NeedleFinder::new(&word, false);
            for start in [WINDOW - len, WINDOW + 1 - len, WINDOW - 1, WINDOW] {
                file.write_all_at(&word, start as u64).unwrap();
                assert!(finder.scan(&file, size, &mut buf, None, 0, None).is_none());
                file.write_all_at(&zeros, start as u64).unwrap();
            }
            assert!(
                finder
                    .scan(&file, size, &mut buf, None, 0, None)
                    .unwrap()
                    .complete
            );
        }
        let long = vec![b'x'; WINDOW / 2 + 1];
        let finder = NeedleFinder::new(&long, false);
        assert!(finder.scan(&file, size, &mut buf, None, 0, None).is_none());
    }

    #[test]
    fn context_merges_overlapping_ranges_and_tracks_omitted_lines() {
        let file = tempfile::tempfile().unwrap();
        let data = b"!\nA\n!\nB\nC\nD\nE\n!\n!";
        file.write_all_at(data, 0).unwrap();
        let finder = NeedleFinder::new(b"!", false);
        let actual = finder
            .scan(&file, data.len() as u64, &mut Vec::new(), Some(0), 1, None)
            .unwrap();
        assert!(actual.complete);
        assert_eq!(actual.bytes, b"!\nA\n!\nB\nE\n!\n!");
        assert_eq!(
            actual.positions,
            [(0, 1), (2, 2), (4, 3), (6, 4), (12, 7), (14, 8), (16, 9)]
        );
    }

    #[test]
    fn a_window_ending_at_eof_keeps_its_unterminated_line() {
        let file = tempfile::tempfile().unwrap();
        let size = WINDOW as u64;
        file.set_len(size).unwrap();
        file.write_all_at(b"\nhit", size - 4).unwrap();
        let finder = NeedleFinder::new(b"hit", false);
        let mut buf = Vec::new();
        let lines = finder
            .scan(&file, size, &mut buf, Some(1), 0, None)
            .unwrap();
        assert_eq!(lines.bytes, b"hit");
        assert_eq!(lines.positions, [(size - 3, 2)]);
        assert!(lines.complete);
        assert!(buf.capacity() <= 2 * WINDOW);
    }

    #[test]
    fn an_incomplete_line_or_context_requires_a_full_read() {
        let file = tempfile::tempfile().unwrap();
        let finder = NeedleFinder::new(b"hit", false);
        let mut buf = Vec::new();
        for (data, window, context) in [(b"hit".as_slice(), WINDOW, 0), (b"hit\n", MAX_BYTES, 1)] {
            let size = window as u64 + 1;
            file.set_len(size).unwrap();
            file.write_all_at(data, 0).unwrap();
            assert!(
                finder
                    .scan(&file, size, &mut buf, Some(1), context, None)
                    .is_none()
            );
        }
    }

    #[test]
    fn consecutive_hits_after_an_overlapping_read_keep_distinct_offsets() {
        let file = tempfile::tempfile().unwrap();
        let size = 2 * WINDOW as u64;
        file.set_len(size).unwrap();
        let at = WINDOW as u64 + 4;
        file.write_all_at(b"\nhit\nhit\n", at).unwrap();
        let lines = NeedleFinder::new(b"hit", false)
            .scan(&file, size, &mut Vec::new(), Some(0), 0, None)
            .unwrap();
        assert_eq!(lines.bytes, b"hit\nhit\n");
        assert_eq!(lines.positions, [(at + 1, 2), (at + 5, 3)]);
    }

    #[test]
    fn rejected_prefix_stops_retrying_at_the_candidate_limit() {
        let file = tempfile::tempfile().unwrap();
        let data = b"hit\n".repeat(MAX_LINES + 1);
        file.write_all_at(&data, 0).unwrap();
        let item = FileItem::new_raw(0, data.len() as u64, 0, None, false);
        let finder = NeedleFinder::new(b"hit", false);
        let options = GrepSearchOptions {
            max_matches_per_file: MAX_LINES,
            ..Default::default()
        };
        let filter = LiteralFilter::new(&finder, &options, Scope::Lines, &[], false);
        let mut calls = 0;
        let mut reject = |_: &[u8]| {
            calls += 1;
            assert_eq!(calls, 1);
            Vec::new()
        };
        let budget = ContentCacheBudget::unlimited();
        assert!(
            filter
                .search_large(&budget, &file, &item, &mut Vec::new(), &mut reject)
                .is_none()
        );
        assert_eq!(calls, 1);
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn requiring_a_second_word_cannot_poison_a_broader_search() {
        let finder = NeedleFinder::new(b"red", true);
        let options = GrepSearchOptions::default();
        let make = |second: &'static [u8]| {
            LiteralFilter::new(&finder, &options, Scope::Lines, second, false)
        };
        let red = make(b"");
        let blue = make(b"blue");
        let green = make(b"green");
        let broad = CachedLines::new(&red, Lines::default());
        let narrow = CachedLines::new(&blue, Lines::default());
        let reuse = |cache: &CachedLines, query: &LiteralFilter| {
            cache.search(query, &mut |_| unreachable!()).is_some()
        };
        assert!(reuse(&broad, &blue));
        assert!(reuse(&narrow, &blue));
        assert!(!reuse(&narrow, &green));
        assert!(!reuse(&narrow, &red));
    }

    #[test]
    fn newline_counts_include_full_groups_and_a_partial_row() {
        let mut bytes = vec![b'\n'; WINDOW - 1];
        bytes[WINDOW / 2] = b'x';
        assert_eq!(count_lines(&bytes), (WINDOW - 2) as u64);
    }

    #[test]
    fn windows_keep_boundary_matches_and_reject_truncated_reads() {
        let file = tempfile::tempfile().unwrap();
        let mut buf = Vec::new();
        let size = 2 * WINDOW as u64;
        file.set_len(size).unwrap();
        let finder = NeedleFinder::new(b"boundary", true);
        assert_eq!(
            finder.scan(&file, size, &mut buf, Some(0), 0, None),
            Some(Lines {
                complete: true,
                ..Default::default()
            })
        );
        assert_eq!(
            finder.scan(&file, size + 1, &mut buf, Some(0), 0, None),
            None
        );
        file.write_all_at(b"BoUnDaRy", size / 2 - 4).unwrap();
        assert_eq!(finder.scan(&file, size, &mut buf, Some(0), 0, None), None);
        let exact = NeedleFinder::new(b"boundary", false);
        assert_eq!(
            exact.scan(&file, size, &mut buf, Some(0), 0, None),
            Some(Lines {
                complete: true,
                ..Default::default()
            })
        );
        file.write_all_at(b"\nboundary", size - 9).unwrap();
        assert_eq!(
            exact.scan(&file, size, &mut buf, Some(0), 0, None),
            Some(Lines {
                bytes: b"boundary".to_vec(),
                positions: vec![(size - 8, 2)],
                complete: true
            })
        );
        assert_eq!(exact.scan(&file, size, &mut buf, None, 0, None), None);
    }

    #[test]
    fn overlap_preserves_line_numbers_and_offsets() {
        let file = tempfile::tempfile().unwrap();
        let size = 2 * WINDOW as u64;
        file.set_len(size).unwrap();
        let finder = NeedleFinder::new(b"abcde", false);
        let mut buf = Vec::new();
        for (text, start, lines_before) in [
            (b"\nabcde\n___", WINDOW - 2, 1),
            (b"\nx_\nabcde\n", WINDOW + 1, 2),
        ] {
            file.write_all_at(text, WINDOW as u64 - 3).unwrap();
            assert_eq!(
                finder.scan(&file, size, &mut buf, Some(0), 0, None),
                Some(Lines {
                    bytes: b"abcde\n".to_vec(),
                    positions: vec![(start as u64, lines_before + 1)],
                    complete: true
                })
            );
        }
    }

    #[test]
    fn long_lines_keep_offsets_at_both_window_sizes() {
        let file = tempfile::tempfile().unwrap();
        let mut data = b"first\n".to_vec();
        let row = data.len();
        data.resize(2 * WINDOW, b'x');
        data.extend_from_slice(b"needle\n");
        let end = data.len();
        data.resize(3 * WINDOW, b'\n');
        let last = data.len();
        data.extend_from_slice(b"needle");
        file.write_all_at(&data, 0).unwrap();
        let finder = NeedleFinder::new(b"needle", false);
        let lines = finder
            .scan(&file, data.len() as u64, &mut Vec::new(), Some(0), 0, None)
            .unwrap();
        assert!(lines.complete);
        assert_eq!(
            lines.positions,
            [(row as u64, 2), (last as u64, (last - end) as u64 + 3)]
        );
        assert_eq!(lines.bytes, [&data[row..end], &data[last..]].concat());
    }

    #[test]
    fn candidate_lines_stay_bounded_even_without_a_match_limit() {
        let file = tempfile::tempfile().unwrap();
        let finder = NeedleFinder::new(b"hit", false);
        let mut buf = Vec::new();
        for (width, cap) in [(128, MAX_LINES), (MAX_BYTES / 32, 32)] {
            let row = format!("{:<width$}\n", "hit", width = width - 1);
            let data = row.repeat(cap + 1);
            file.set_len(0).unwrap();
            file.write_all_at(data.as_bytes(), 0).unwrap();
            let size = data.len() as u64;
            assert!(
                finder
                    .scan(&file, size, &mut buf, Some(0), 0, None)
                    .is_none()
            );
            let prefix = finder
                .scan(&file, size, &mut buf, Some(cap), 0, None)
                .unwrap();
            assert_eq!(prefix.bytes, &data.as_bytes()[..width * cap]);
            assert_eq!(prefix.positions.len(), cap);
            assert!(!prefix.complete);
        }
    }
}
