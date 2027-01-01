use std::{cell::Cell, io, ops::Range};

use crate::{
    LineTerminator, Match, Matcher, Searcher, SearcherBuilder, Sink, SinkError, SinkFinish,
    SinkMatch,
};

#[test]
fn match_ranges_use_byte_offsets() {
    let m = Match::zero(1).with_end(3).offset(2);
    assert_eq!(m, Match::new(3, 5));
    assert_eq!(m.len(), 2);
    assert!(!m.is_empty());
    assert!(Match::zero(2).is_empty());
    let s = "fffé!";
    assert_eq!(&s[m], "é");
    let mut bytes = s.as_bytes().to_vec();
    assert_eq!(&bytes.as_slice()[m], "é".as_bytes());
    bytes.as_mut_slice()[m].copy_from_slice(b"ok");
    assert_eq!(bytes, b"fffok!");
}

struct Literal<'a>(&'a [u8], Option<LineTerminator>, Cell<usize>);

impl Matcher for Literal<'_> {
    type Error = &'static str;

    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, Self::Error> {
        let remaining = self
            .2
            .get()
            .checked_sub(1)
            .ok_or("search did not advance")?;
        self.2.set(remaining);
        Ok(memchr::memmem::find(&haystack[at..], self.0)
            .map(|i| Match::new(at + i, at + i + self.0.len())))
    }

    fn line_terminator(&self) -> Option<LineTerminator> {
        self.1
    }
}

struct Events<'a> {
    buf: &'a [u8],
    lines: Vec<(Range<usize>, Option<u64>)>,
    limit: usize,
    started: bool,
    finished: Option<u64>,
}

impl<'a> Events<'a> {
    fn new(buf: &'a [u8], limit: usize) -> Self {
        Self {
            buf,
            lines: vec![],
            limit,
            started: false,
            finished: None,
        }
    }
}

impl Sink for Events<'_> {
    type Error = io::Error;

    fn begin(&mut self, _: &Searcher) -> io::Result<bool> {
        assert!(!self.started);
        self.started = true;
        Ok(self.limit != 0)
    }

    fn matched(&mut self, _: &Searcher, m: &SinkMatch<'_>) -> io::Result<bool> {
        assert!(self.started && self.finished.is_none());
        assert!(self.lines.len() < self.limit);
        let range = m.bytes_range_in_buffer();
        assert!(!range.is_empty());
        assert_eq!(m.buffer(), self.buf);
        assert_eq!(m.bytes(), &self.buf[range.clone()]);
        assert_eq!(m.absolute_byte_offset(), range.start as u64);
        self.lines.push((range, m.line_number()));
        Ok(self.lines.len() < self.limit)
    }

    fn finish(&mut self, _: &Searcher, f: &SinkFinish) -> io::Result<()> {
        assert!(self.started);
        assert_eq!(self.finished.replace(f.byte_count()), None);
        Ok(())
    }
}

fn search(
    searcher: &Searcher,
    needle: &[u8],
    bytes: &[u8],
    limit: usize,
) -> Vec<(Range<usize>, Option<u64>)> {
    let literal = Literal(needle, None, Cell::new(bytes.len()));
    let mut events = Events::new(bytes, limit);
    searcher.search_slice(&literal, bytes, &mut events).unwrap();
    assert_eq!(events.finished, Some(bytes.len() as u64));
    events.lines
}

#[test]
fn reports_one_hit_per_line_and_obeys_cancellation() {
    let single = Searcher::default();
    assert!(!single.multi_line());
    let multi = SearcherBuilder::default().multi_line(true).build();
    let bytes = b"\xff\nx x\r\n\nx\nz\nx";
    for searcher in [&single, &multi] {
        for limit in 0..=4 {
            let expected = [(2..7, Some(2)), (8..10, Some(4)), (12..13, Some(6))];
            assert_eq!(
                search(searcher, b"x", bytes, limit),
                expected[..limit.min(3)]
            );
        }
        assert!(search(searcher, b"x", b"", 1).is_empty());
        assert!(search(searcher, b"x", b"none\n", 1).is_empty());
    }
}

#[test]
fn multiline_merges_only_touching_lines() {
    let multi = SearcherBuilder::new()
        .line_number(false)
        .multi_line(true)
        .build();
    assert!(multi.multi_line());
    assert!(!multi.line_number());
    let buf = b"xa\nb\na\nb\n-\na\nbc";
    assert_eq!(
        search(&multi, b"a\nb", buf, 3),
        [(0..9, None), (11..15, None)]
    );
    assert_eq!(search(&multi, b"", b"ab\ncd\n", 1), [(0..6, None)]);
    assert_eq!(
        search(&Searcher::new(), b"", b"ab\ncd\n", 2),
        [(0..3, Some(1)), (3..6, Some(2))]
    );
}

#[test]
fn terminator_agreement_selects_single_line_search() {
    let lf = LineTerminator::default();
    let nul = LineTerminator::byte(0);
    let searcher = SearcherBuilder::new().multi_line(true).build();
    let bytes = b"x\nx\n";
    let x = Literal(b"x", Some(lf), Cell::new(5));
    assert_eq!(
        <&Literal>::find_at(&&x, bytes, 1),
        Ok(Some(Match::new(2, 3)))
    );
    assert!(searcher.line_number());
    assert_eq!(searcher.line_terminator(), lf);
    assert!(!searcher.multi_line_with_matcher(&x));
    let mut events = Events::new(bytes, 2);
    searcher.search_slice(&x, bytes, &mut events).unwrap();
    assert_eq!(events.lines, [(0..2, Some(1)), (2..4, Some(2))]);

    let incompatible = Literal(b"x", Some(nul), Cell::new(0));
    let mut events = Events::new(bytes, 2);
    let error = searcher
        .search_slice(&incompatible, bytes, &mut events)
        .unwrap_err();
    assert!(error.to_string().contains("mismatched line terminators"));
    assert!(!events.started);
}

#[test]
fn errors_abort_without_finish() {
    for multi in [false, true] {
        let searcher = SearcherBuilder::new().multi_line(multi).build();
        let mut events = Events::new(b"x", 1);
        let matcher = Literal(b"x", None, Cell::new(0));
        let err = searcher
            .search_slice(matcher, b"x", &mut events)
            .unwrap_err();
        assert_eq!(err.to_string(), "search did not advance");
        assert!(events.started && events.finished.is_none());
    }
    let error = io::Error::error_io(io::ErrorKind::BrokenPipe.into());
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

#[test]
fn end_anchor_skips_empty_trailing_line() {
    #[derive(Default)]
    struct End(Cell<bool>);
    impl Matcher for End {
        type Error = crate::NoError;

        fn find_at(&self, buf: &[u8], _: usize) -> Result<Option<Match>, Self::Error> {
            assert!(!self.0.replace(true), "search revisited EOF");
            Ok(Some(Match::zero(buf.len())))
        }
    }

    for multi in [false, true] {
        let searcher = SearcherBuilder::new().multi_line(multi).build();
        assert_eq!(searcher.multi_line_with_matcher(End::default()), multi);
        for buf in [b"first\nlast".as_slice(), b"first\nlast\n"] {
            let mut events = Events::new(buf, 1);
            searcher
                .search_slice(End::default(), buf, &mut events)
                .unwrap();
            if buf.ends_with(b"\n") {
                assert!(events.lines.is_empty());
            } else {
                assert_eq!(events.lines, [(6..10, Some(2))]);
            }
        }
    }
}

#[test]
fn default_sink_starts_and_propagates_write_errors() {
    struct Broken;
    impl Sink for Broken {
        type Error = io::Error;

        fn matched(&mut self, _: &Searcher, _: &SinkMatch<'_>) -> io::Result<bool> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }
    for multi in [true, false] {
        let s = SearcherBuilder::new().multi_line(multi).build();
        let literal = Literal(b"x", None, Cell::new(2));
        s.search_slice(&literal, b"y", Broken).unwrap();
        let err = s.search_slice(&literal, b"x", Broken).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }
}
