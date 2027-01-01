use crate::index::bigram_filter::{BigramFilter, normalized_key};
use regex_syntax::hir::{Class, Hir, HirKind};
use smallvec::SmallVec;
use std::borrow::Cow;

const MAX_CLASS_EXPAND: usize = 16;

type ByteSet = SmallVec<[u8; MAX_CLASS_EXPAND]>;

#[derive(Debug, Clone)]
pub enum BigramQuery {
    Any,
    /// A consecutive bigram key to look up in the main index.
    Consec(u16),
    /// A skip-1 bigram key to look up in the skip sub-index.
    Skip1(u16),
    /// All children must match (intersect posting lists).
    And(Vec<BigramQuery>),
    /// At least one child must match (union posting lists).
    Or(Vec<BigramQuery>),
}

/// SIMD-friendly bitwise OR of two equal-length bitsets.
#[inline]
fn bitset_or(a: &mut [u64], b: &[u64]) {
    a.iter_mut().zip(b.iter()).for_each(|(x, y)| *x |= *y);
}

/// SIMD-friendly bitwise AND of two equal-length bitsets.
#[inline]
fn bitset_and(a: &mut [u64], b: &[u64]) {
    a.iter_mut().zip(b.iter()).for_each(|(x, y)| *x &= *y);
}

impl BigramQuery {
    pub fn is_any(&self) -> bool {
        matches!(self, BigramQuery::Any)
    }

    pub(crate) fn evaluate(&self, index: &BigramFilter) -> Option<Vec<u64>> {
        let mut candidates = self.evaluate_cow(index)?.into_owned();
        index.include_incomplete(&mut candidates);
        Some(candidates)
    }

    fn evaluate_cow<'a>(&self, index: &'a BigramFilter) -> Option<Cow<'a, [u64]>> {
        match self {
            BigramQuery::Any => None,

            BigramQuery::Consec(key) => index.column_bitset(*key),

            BigramQuery::Skip1(key) => index.skip_index()?.column_bitset(*key),

            BigramQuery::And(children) => {
                let mut result: Option<Vec<u64>> = None;
                for child in children {
                    if let Some(child_bits) = child.evaluate_cow(index) {
                        result = Some(match result {
                            None => child_bits.into_owned(),
                            Some(mut r) => {
                                bitset_and(&mut r, &child_bits);
                                r
                            }
                        });
                    }
                }
                result.map(Cow::Owned)
            }

            BigramQuery::Or(children) => {
                if children.is_empty() {
                    return None;
                }
                let mut result: Option<Vec<u64>> = None;
                for child in children {
                    // Any branch can't be filtered -> whole OR can't be filtered
                    let child_bits = child.evaluate_cow(index)?;
                    result = Some(match result {
                        None => child_bits.into_owned(),
                        Some(mut r) => {
                            bitset_or(&mut r, &child_bits);
                            r
                        }
                    });
                }
                result.map(Cow::Owned)
            }
        }
    }
}

struct HirInfo {
    query: BigramQuery,
    first: Option<ByteSet>,
    last: Option<ByteSet>,
    can_be_empty: bool,
}

impl HirInfo {
    fn empty() -> Self {
        Self {
            query: BigramQuery::Any,
            first: Some(ByteSet::new()),
            last: Some(ByteSet::new()),
            can_be_empty: true,
        }
    }
}

// Unknown columns cannot rule out a file. Each tracked probe spends at most one miss.
pub(crate) fn fuzzy_bitset(index: &BigramFilter, pattern: &str) -> Option<Vec<u64>> {
    const PROBES: usize = 7;
    let keys: SmallVec<[_; 32]> = pattern
        .as_bytes()
        .array_windows()
        .filter_map(|&[a, b]| normalized_key(a, b))
        .collect();
    let last = keys.len().checked_sub(1)?;
    let intervals = last.min(PROBES - 1);
    let allowed = (pattern.len() / 3).min(2).min(intervals);
    let mut columns: SmallVec<[_; PROBES]> = (0..=intervals)
        .filter_map(|i| {
            let pos = i.checked_mul(last)? / intervals.max(1);
            index.common_column_bitset(keys[pos])
        })
        .collect();
    if columns.len() <= allowed {
        return None;
    }

    let mut candidates = columns.pop()?.into_owned();
    if columns.len() == allowed {
        // One hit is enough.
        for column in &columns {
            bitset_or(&mut candidates, column);
        }
    } else {
        // Keep the masks for one and two misses on the stack. Update contiguous words together.
        debug_assert!((1..=2).contains(&allowed));
        const CHUNK: usize = 32;
        for (chunk, part) in candidates.chunks_mut(CHUNK).enumerate() {
            let mut one = [u64::MAX; CHUNK];
            let mut two = [u64::MAX; CHUNK];
            for column in &columns {
                let bits = &column[chunk * CHUNK..][..part.len()];
                for i in 0..part.len() {
                    two[i] = two[i] & bits[i] | one[i];
                    one[i] = one[i] & bits[i] | part[i];
                    part[i] &= bits[i];
                }
            }
            let answer = if allowed == 1 { &one } else { &two };
            part.copy_from_slice(&answer[..part.len()]);
        }
    }
    index.include_incomplete(&mut candidates);
    Some(candidates)
}

pub(crate) fn parse_regex_hir(pattern: &str, insensitive: bool) -> Option<Hir> {
    regex_syntax::ParserBuilder::new()
        .unicode(false)
        .utf8(false)
        .multi_line(true)
        .case_insensitive(insensitive)
        .build()
        .parse(pattern)
        .ok()
}

pub(crate) fn regex_to_bigram_query(hir: &Hir) -> BigramQuery {
    decompose(hir).query
}

fn decompose(hir: &Hir) -> HirInfo {
    let can_be_empty = hir.properties().minimum_len().is_none_or(|n| n == 0);
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => HirInfo::empty(),
        HirKind::Literal(lit) => decompose_literal(&lit.0),
        HirKind::Class(class) => {
            let bytes = expand_class(class);
            HirInfo {
                query: BigramQuery::Any,
                first: bytes.clone(),
                last: bytes,
                can_be_empty,
            }
        }
        HirKind::Repetition(rep) => {
            let mut inner = decompose(&rep.sub);
            if rep.min == 0 {
                inner.query = BigramQuery::Any;
            } else if rep.min >= 2
                && !inner.can_be_empty
                && let Some(pair) = cross(&inner, &inner, BigramQuery::Consec)
            {
                inner.query = simplify_and(vec![inner.query, pair]);
            }
            inner.can_be_empty = can_be_empty;
            inner
        }
        HirKind::Capture(cap) => decompose(&cap.sub),
        HirKind::Concat(parts) => decompose_concat(parts),
        HirKind::Alternation(alts) => {
            let branches: Vec<_> = alts.iter().map(decompose).collect();
            HirInfo {
                first: edges(branches.iter().map(|b| (&b.first, true))),
                last: edges(branches.iter().map(|b| (&b.last, true))),
                query: simplify_or(branches.into_iter().map(|b| b.query).collect()),
                can_be_empty,
            }
        }
    }
}

fn decompose_literal(bytes: &[u8]) -> HirInfo {
    if bytes.is_empty() {
        return HirInfo::empty();
    }
    let mut pairs = Vec::new();
    for &[a, b] in bytes.array_windows() {
        if let Some(key) = normalized_key(a, b) {
            pairs.push(BigramQuery::Consec(key));
        }
    }
    for &[a, _, b] in bytes.array_windows() {
        if let Some(key) = normalized_key(a, b) {
            pairs.push(BigramQuery::Skip1(key));
        }
    }

    let edge = |b: u8| {
        (b' '..=b'~')
            .contains(&b)
            .then(|| smallvec::smallvec![b.to_ascii_lowercase()])
    };
    HirInfo {
        query: simplify_and(pairs),
        first: edge(bytes[0]),
        last: edge(bytes[bytes.len() - 1]),
        can_be_empty: false,
    }
}

fn decompose_concat(parts: &[Hir]) -> HirInfo {
    let infos: Vec<_> = parts.iter().map(decompose).collect();
    let mut pairs = Vec::new();
    for [left, right] in infos.array_windows() {
        if !left.can_be_empty && !right.can_be_empty {
            pairs.extend(cross(left, right, BigramQuery::Consec));
        }
    }
    for (i, [left, _, right]) in infos.array_windows().enumerate() {
        let middle = parts[i + 1].properties();
        if !left.can_be_empty
            && !right.can_be_empty
            && middle.minimum_len() == Some(1)
            && middle.maximum_len() == Some(1)
        {
            pairs.extend(cross(left, right, BigramQuery::Skip1));
        }
    }
    let first = edges(infos.iter().map(|i| (&i.first, i.can_be_empty)));
    let last = edges(infos.iter().rev().map(|i| (&i.last, i.can_be_empty)));
    let can_be_empty = infos.iter().all(|i| i.can_be_empty);
    pairs.extend(infos.into_iter().map(|i| i.query));
    HirInfo {
        query: simplify_and(pairs),
        first,
        last,
        can_be_empty,
    }
}

fn insert(set: &mut ByteSet, byte: u8) -> Option<()> {
    if !set.contains(&byte) {
        if set.len() == MAX_CLASS_EXPAND {
            return None;
        }
        set.push(byte);
    }
    Some(())
}

fn expand_class(class: &Class) -> Option<ByteSet> {
    // One unindexable alternative makes the entire boundary optional.
    let ascii;
    let class = match class {
        Class::Bytes(bytes) => bytes,
        Class::Unicode(chars) => {
            ascii = chars.to_byte_class()?;
            &ascii
        }
    };
    let mut set = ByteSet::new();
    for range in class.iter() {
        if range.start() < b' ' || range.end() > b'~' {
            return None;
        }
        for b in range.start()..=range.end() {
            insert(&mut set, b.to_ascii_lowercase())?;
        }
    }
    Some(set)
}

// Empty sets are zero-width. An unknown edge, even on an optional part, rules out filtering.
fn edges<'a>(parts: impl Iterator<Item = (&'a Option<ByteSet>, bool)>) -> Option<ByteSet> {
    let mut result = ByteSet::new();
    for (edge, more) in parts {
        for &byte in edge.as_ref()? {
            insert(&mut result, byte)?;
        }
        if !more {
            break;
        }
    }
    Some(result)
}

fn cross(left: &HirInfo, right: &HirInfo, pair: fn(u16) -> BigramQuery) -> Option<BigramQuery> {
    let last = left.last.as_ref()?;
    let first = right.first.as_ref()?;
    let mut choices = Vec::with_capacity(last.len() * first.len());
    for &a in last {
        for &b in first {
            choices.push(pair(u16::from_be_bytes([a, b])));
        }
    }
    Some(simplify_or(choices))
}

fn simplify_and(children: Vec<BigramQuery>) -> BigramQuery {
    let mut flat: Vec<BigramQuery> = Vec::new();
    for child in children {
        match child {
            BigramQuery::Any => {}
            BigramQuery::And(inner) => flat.extend(inner),
            other => flat.push(other),
        }
    }
    match flat.len() {
        0 => BigramQuery::Any,
        1 => flat.into_iter().next().unwrap(),
        _ => BigramQuery::And(flat),
    }
}

fn simplify_or(children: Vec<BigramQuery>) -> BigramQuery {
    if children.iter().any(|c| c.is_any()) {
        return BigramQuery::Any;
    }
    let mut flat: Vec<BigramQuery> = Vec::new();
    for child in children {
        match child {
            BigramQuery::Or(inner) => flat.extend(inner),
            other => flat.push(other),
        }
    }
    match flat.len() {
        0 => BigramQuery::Any,
        1 => flat.into_iter().next().unwrap(),
        _ => BigramQuery::Or(flat),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::bigram_filter::BigramIndexBuilder;

    fn regex_to_bigram_query(pattern: &str) -> BigramQuery {
        parse_regex_hir(pattern, false)
            .as_ref()
            .map_or(BigramQuery::Any, super::regex_to_bigram_query)
    }

    /// Build a tiny index from the given file contents for testing.
    fn build_test_index(files: &[&[u8]]) -> BigramFilter {
        let n = files.len();
        let consec_builder = BigramIndexBuilder::new(n);
        let skip_builder = BigramIndexBuilder::new(n);
        for (i, content) in files.iter().enumerate() {
            consec_builder.add_file_content(&skip_builder, i, content);
        }
        let mut idx = consec_builder.compress(Some(0));
        idx.set_skip_index(skip_builder.compress(Some(0)));
        idx
    }

    #[test]
    fn fuzzy_probes_keep_the_same_miss_budget_for_all_file_masks() {
        // Vary the bits between chunks and include a partial final word.
        let mask = |i: usize| (i ^ (i >> 6)) as u32 & 127;
        let rows: Vec<_> = (0..2177)
            .map(|i| {
                let mask = mask(i);
                let mut content = vec![b'\n'; 2];
                for (bit, pair) in b"abcdefgh".array_windows::<2>().enumerate() {
                    if mask & (1 << bit) != 0 {
                        content.extend(pair);
                        content.push(b'\n');
                    }
                }
                content
            })
            .collect();
        let index = build_test_index(&rows.iter().map(Vec::as_slice).collect::<Vec<_>>());
        for pattern in ["a", "x", "xy", "aab", "abcXYZ"] {
            assert!(fuzzy_bitset(&index, pattern).is_none(), "{pattern}");
        }
        for (pattern, probes, allowed) in [
            ("ab", 1u32, 0),
            ("abc", 3, 1),
            ("abcd", 7, 1),
            ("abcdef", 31, 2),
            ("abcdefgh", 127, 2),
            ("abbccddeeffggh", 127, 2),
            ("abcdeXY", 15, 2),
            ("abab", 1, 0),
        ] {
            let bits = fuzzy_bitset(&index, pattern).unwrap();
            for i in 0..rows.len() {
                let mask = mask(i);
                assert_eq!(
                    BigramFilter::is_candidate(&bits, i),
                    (probes & !mask).count_ones() <= allowed,
                    "{pattern} {mask:07b}"
                );
            }
        }
    }

    #[test]
    fn literal_pattern() {
        let idx = build_test_index(&[
            b"hello world",     // 0: contains "hello"
            b"goodbye world",   // 1: no "hello"
            b"say hello there", // 2: contains "hello"
        ]);

        let q = regex_to_bigram_query("hello");
        assert!(!q.is_any());

        let candidates = q.evaluate(&idx).unwrap();
        assert!(BigramFilter::is_candidate(&candidates, 0));
        assert!(!BigramFilter::is_candidate(&candidates, 1));
        assert!(BigramFilter::is_candidate(&candidates, 2));
    }

    #[test]
    fn alternation() {
        let idx = build_test_index(&[
            b"has foo in it", // 0
            b"has bar in it", // 1
            b"has xyz in it", // 2
        ]);

        let q = regex_to_bigram_query("foo|bar");
        assert!(!q.is_any());

        let candidates = q.evaluate(&idx).unwrap();
        assert!(BigramFilter::is_candidate(&candidates, 0));
        assert!(BigramFilter::is_candidate(&candidates, 1));
        // xyz doesn't contain foo or bar bigrams
        assert!(!BigramFilter::is_candidate(&candidates, 2));
    }

    #[test]
    fn wildcard_concat() {
        let idx = build_test_index(&[
            b"foo something bar", // 0
            b"foo only",          // 1: has foo but not bar
            b"only bar",          // 2: has bar but not foo
        ]);

        let q = regex_to_bigram_query("foo.*bar");
        assert!(!q.is_any());

        let candidates = q.evaluate(&idx).unwrap();
        assert!(BigramFilter::is_candidate(&candidates, 0));
        // file 1 and 2 should be filtered (missing bigrams from "bar" / "foo")
        assert!(!BigramFilter::is_candidate(&candidates, 1));
        assert!(!BigramFilter::is_candidate(&candidates, 2));
    }

    #[test]
    fn sparse1_across_dot() {
        // "a.b" should produce a skip-1 bigram (a,b)
        let idx = build_test_index(&[
            b"axb", // 0: has sparse-1 (a,b)
            b"ayb", // 1: has sparse-1 (a,b)
            b"xyz", // 2: no (a,b) at all
        ]);

        let q = regex_to_bigram_query("a.b");
        assert!(!q.is_any());

        let candidates = q.evaluate(&idx).unwrap();
        assert!(BigramFilter::is_candidate(&candidates, 0));
        assert!(BigramFilter::is_candidate(&candidates, 1));
        assert!(!BigramFilter::is_candidate(&candidates, 2));
    }

    #[test]
    fn sparse1_across_digit() {
        // "foo\dbar" -> sparse-1 (o,b) across \d
        let idx = build_test_index(&[
            b"foo3bar baz", // 0: has all bigrams
            b"foobar baz",  // 1: has consecutive (o,b) but pattern needs sparse-1
            b"xyz only",    // 2: no relevant bigrams
        ]);

        let q = regex_to_bigram_query(r"foo\dbar");
        assert!(!q.is_any());

        let candidates = q.evaluate(&idx).unwrap();
        assert!(BigramFilter::is_candidate(&candidates, 0));
        // file 1 may or may not match depending on what bigrams are in the index
        // (it has all the literal bigrams and also o,b as both consec and skip-1)
        // The important thing is file 2 is excluded:
        assert!(!BigramFilter::is_candidate(&candidates, 2));
    }

    #[test]
    fn patterns_without_a_required_pair_leave_all_files_eligible() {
        for pattern in [
            ".*",
            "a",
            "[invalid",
            "a..b",
            "a.?b",
            "a.+b",
            "a?.b",
            "a.b?",
            r"[\ta]x",
            r"[\x7fa]x",
        ] {
            assert!(regex_to_bigram_query(pattern).is_any(), "{pattern}");
        }
    }

    #[test]
    fn printable_class_endpoints_and_optional_capture_edges_are_indexed() {
        let index = build_test_index(&[b"xyz", b"xz", b"xy", b"yz", b" x", b"~x", b"ax"]);
        for (pattern, mask) in [
            ("x(y?z)", 0b0000111),
            ("(xy?)z", 0b0001011),
            ("[ a]x", 0b1010000),
            ("[a~]x", 0b1100000),
        ] {
            assert_eq!(
                regex_to_bigram_query(pattern).evaluate(&index),
                Some(vec![mask]),
                "{pattern}"
            );
        }
    }

    #[test]
    fn optional_group_excluded() {
        let q = regex_to_bigram_query("foo(bar)?baz");
        assert!(!q.is_any());

        let idx = build_test_index(&[
            b"foobaz content",    // 0: has foo+baz bigrams (bar absent)
            b"foobarbaz content", // 1: has everything
            b"xyz only",          // 2: nothing
        ]);

        let candidates = q.evaluate(&idx).unwrap();
        assert!(BigramFilter::is_candidate(&candidates, 0));
        assert!(BigramFilter::is_candidate(&candidates, 1));
        assert!(!BigramFilter::is_candidate(&candidates, 2));
    }

    #[test]
    fn repetition_requires_a_boundary_pair_only_for_two_nonempty_copies() {
        let index = build_test_index(&[b"ababab", b"abonly", b"xyz"]);
        let candidates = |pattern| regex_to_bigram_query(pattern).evaluate(&index);
        assert_eq!(candidates("(ab)*"), None);
        assert_eq!(candidates("(ab)+"), Some(vec![0b011]));
        assert_eq!(candidates("(ab){2,}"), Some(vec![0b001]));
        assert_eq!(candidates("(a?){2,}"), None);
    }

    #[test]
    fn whitespace_is_not_always_a_space() {
        let query = regex_to_bigram_query(r"fn\s+\w+");
        let index = build_test_index(&[b"fn example", b"fn\texample", b"let example"]);
        assert_eq!(query.evaluate(&index), Some(vec![0b011]));
    }

    #[test]
    fn single_pair_across_a_capture_uses_one_column() {
        let q = regex_to_bigram_query("a(b)");
        assert!(matches!(q, BigramQuery::Consec(key) if key == u16::from_be_bytes(*b"ab")));
    }

    #[test]
    fn character_class_cross_boundary() {
        // [abc]de -> cross-boundary OR(ad,bd,cd) + bigram de
        // All three class variants must appear in the corpus so the OR
        // branches are tracked in the index (untracked bigrams make the
        // OR conservatively return None, which is correct but untestable).
        let idx = build_test_index(&[
            b"ade content", // 0: has ad
            b"bde content", // 1: has bd
            b"cde content", // 2: has cd
            b"xde content", // 3: has de but not ad/bd/cd
        ]);

        let q = regex_to_bigram_query("[abc]de");
        assert!(!q.is_any());

        let candidates = q.evaluate(&idx).unwrap();
        assert!(BigramFilter::is_candidate(&candidates, 0));
        assert!(BigramFilter::is_candidate(&candidates, 1));
        assert!(BigramFilter::is_candidate(&candidates, 2));
        // file 3 doesn't have ad/bd/cd so should be filtered
        assert!(!BigramFilter::is_candidate(&candidates, 3));
    }

    fn has_consec(q: &BigramQuery, a: u8, b: u8) -> bool {
        let Some(key) = normalized_key(a, b) else {
            return false;
        };
        match q {
            BigramQuery::Consec(k) => *k == key,
            BigramQuery::And(cs) | BigramQuery::Or(cs) => cs.iter().any(|c| has_consec(c, a, b)),
            _ => false,
        }
    }

    fn has_skip1(q: &BigramQuery, a: u8, b: u8) -> bool {
        let Some(key) = normalized_key(a, b) else {
            return false;
        };
        match q {
            BigramQuery::Skip1(k) => *k == key,
            BigramQuery::And(cs) | BigramQuery::Or(cs) => cs.iter().any(|c| has_skip1(c, a, b)),
            _ => false,
        }
    }

    /// Bigram expectation: `("ab", is_skip1)`.
    /// The 2-char str is the byte pair; C = consecutive, S = skip-1.
    type Bg = (&'static str, bool);
    const C: bool = false;
    const S: bool = true;

    /// Top 15+ commonly used regex patterns from
    /// https://digitalfortress.tech/tips/top-15-commonly-used-regex/
    /// plus typical grep patterns used by agentic tools.
    ///
    /// Each entry: `(regex, Option<&[Bg]>)`.
    ///   - `None`        -> pure classes / unsupported syntax, Any is acceptable.
    ///   - `Some(&[..])` -> must be non-Any, and every listed bigram must appear.
    #[test]
    fn common_regex_patterns() {
        #[rustfmt::skip]
        let cases: &[(&str, Option<&[Bg]>)] = &[
            (r"^\d+$",                                                      None), // 1.  whole numbers
            (r"^\d*\.\d+$",                                                 None), // 2.  decimals
            (r"^\d*(\.\d+)?$",                                              None), // 3.  whole + decimal
            (r"^-?\d*(\.\d+)?$",                                            None), // 4.  neg/pos decimal
            (r"[-]?[0-9]+[,.]?[0-9]*([/][0-9]+[,.]?[0-9]*)*",             None), // 5.  fractions
            (r"^[a-zA-Z0-9]*$",                                             None), // 6.  alphanumeric
            (r"^[a-zA-Z0-9 ]*$",                                            None), // 7.  alphanum + space
            (r"^([a-zA-Z0-9._%-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,6})*$",      None), // 8.  email
            (r"^([a-z0-9_\.\+-]+)@([\da-z\.-]+)\.([a-z\.]{2,6})$",         None), // 9.  email v2
            (r"(?=(.*[0-9]))(?=.*[!@#$%^&*()\[\]{}\-_+=~`|:;<>,./?\x5c])(?=.*[a-z])(?=(.*[A-Z]))(?=(.*)).{8,}", None), // 10. complex pw
            (r"(?=(.*[0-9]))((?=.*[A-Za-z0-9])(?=.*[A-Z])(?=.*[a-z]))^.{8,}$", None), // 11. moderate pw
            (r"^[a-z0-9_-]{3,16}$",                                        None), // 12. username
            (r"(https?://)?(www\.)?[-a-zA-Z0-9@:%._\+~#=]{2,256}\.[a-z]{2,6}\b([-a-zA-Z0-9@:%_\+.~#?&//=]*)", None), // 14. URL optional
            (r"^(([0-9]|[1-9][0-9]|1[0-9]{2}|2[0-4][0-9]|25[0-5])\.){3}([0-9]|[1-9][0-9]|1[0-9]{2}|2[0-4][0-9]|25[0-5])$", None), // 15. IPv4
            (r"(([0-9a-fA-F]{1,4}:){7,7}[0-9a-fA-F]{1,4}|([0-9a-fA-F]{1,4}:){1,7}:|([0-9a-fA-F]{1,4}:){1,6}:[0-9a-fA-F]{1,4}|([0-9a-fA-F]{1,4}:){1,5}(:[0-9a-fA-F]{1,4}){1,2}|([0-9a-fA-F]{1,4}:){1,4}(:[0-9a-fA-F]{1,4}){1,3}|([0-9a-fA-F]{1,4}:){1,3}(:[0-9a-fA-F]{1,4}){1,4}|([0-9a-fA-F]{1,4}:){1,2}(:[0-9a-fA-F]{1,4}){1,5}|[0-9a-fA-F]{1,4}:((:[0-9a-fA-F]{1,4}){1,6})|:((:[0-9a-fA-F]{1,4}){1,7}|:)|fe80:(:[0-9a-fA-F]{0,4}){0,4}%[0-9a-zA-Z]{1,}|::(ffff(:0{1,4}){0,1}:){0,1}((25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9])\.){3,3}(25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9])|([0-9a-fA-F]{1,4}:){1,4}:((25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9])\.){3,3}(25[0-5]|(2[0-4]|1{0,1}[0-9]){0,1}[0-9]))", None), // 16. IPv6
            (r"[12]\d{3}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])",          None), // 17. date
            (r"^(0?[1-9]|1[0-2]):[0-5][0-9]$",                            None), // 18. time 12h
            (r"((1[0-2]|0?[1-9]):([0-5][0-9]) ?([AaPp][Mm]))",            None), // 19. time AM/PM
            (r"^(0[0-9]|1[0-9]|2[0-3]):[0-5][0-9]$",                     None), // 20. time 24h
            (r"^([0-9]|0[0-9]|1[0-9]|2[0-3]):[0-5][0-9]$",               None), // 21. time 24h v2
            (r"(?:[01]\d|2[0123]):(?:[012345]\d):(?:[012345]\d)",          None), // 22. time+sec
            (r"</?[\w\s]*>|<.+[\W]>",                                      None), // 23. HTML tag
            (r"\bon\w+=\S+(?=.*>)",                                        None), // 24. inline JS
            (r"^[a-z0-9]+(?:-[a-z0-9]+)*$",                               None), // 25. slug
            (r"(\b\w+\b)(?=.*\b\1\b)",                                    None), // 26. dup words
            (r"^[\w,\s-]+\.[A-Za-z]{3}$",                                 None), // 27. filename
            (r"^[A-PR-WY][1-9]\d\s?\d{4}[1-9]$",                         None), // 28. HK ID

            // 13. URL with required protocol
            (r"https?://(www\.)?[-a-zA-Z0-9@:%._\+~#=]{2,256}\.[a-z]{2,6}\b([-a-zA-Z0-9@:%_\+.~#?&//=]*)", Some(&[
                ("ht", C), ("tt", C), ("tp", C),    // from "http"
                ("ht", S), ("tp", S),               // from "http" skip-1
                (":/", C), ("//", C),               // from "://"
            ])),

            // 29. fn\s+\w+
            (r"fn\s+\w+", Some(&[("fn", C)])),

            // 30. use\s+crate::
            (r"use\s+crate::", Some(&[
                ("us", C), ("se", C), ("ue", S),    // from "use"
                ("cr", C), ("ra", C), ("at", C),    // from "crate"
                ("te", C), ("::", C),
                ("ca", S), ("rt", S), ("ae", S),    // "crate" skip-1
            ])),

            // 31. unwrap\(\)|expect\(
            (r"unwrap\(\)|expect\(", Some(&[
                ("nw", C), ("wr", C), ("ra", C),    // "unwrap("
                ("ap", C), ("p(", C),
                ("xp", C), ("pe", C), ("ec", C),    // "expect("
                ("ct", C), ("t(", C),
            ])),

            // 32. TODO|FIXME|HACK
            (r"TODO|FIXME|HACK", Some(&[
                ("to", C), ("od", C), ("do", C),    // "TODO"
                ("fi", C), ("ix", C), ("xm", C),    // "FIXME"
                ("me", C),
                ("ha", C), ("ac", C), ("ck", C),    // "HACK"
                ("hc", S), ("ak", S),               // "HACK" skip-1
            ])),
        ];

        for (i, &(pattern, expected)) in cases.iter().enumerate() {
            let q = regex_to_bigram_query(pattern);

            if let Some(bigrams) = expected {
                assert!(
                    !q.is_any(),
                    "#{i} {pattern:?}: expected bigrams but got Any"
                );

                for &(pair, skip) in bigrams {
                    let b = pair.as_bytes();
                    debug_assert_eq!(b.len(), 2, "bigram must be 2 chars: {pair:?}");
                    let found = if skip {
                        has_skip1(&q, b[0], b[1])
                    } else {
                        has_consec(&q, b[0], b[1])
                    };
                    let kind = if skip { "skip-1" } else { "consec" };
                    assert!(found, "#{i} {pattern:?}: missing {kind} bigram {pair:?}");
                }
            }
        }
    }
}
