use super::case::{ascii_swap_case, eq_lowered_case};
use smallvec::SmallVec;

// Byte frequency table stolen from memchr
const BYTE_FREQUENCIES: [u8; 256] = [
    55, 52, 51, 50, 49, 48, 47, 46, 45, 103, 242, 66, 67, 229, 44, 43, // 0x00
    42, 41, 40, 39, 38, 37, 36, 35, 34, 33, 56, 32, 31, 30, 29, 28, // 0x10
    255, 148, 164, 149, 136, 160, 155, 173, 221, 222, 134, 122, 232, 202, 215, 224, // 0x20
    208, 220, 204, 187, 183, 179, 177, 168, 178, 200, 226, 195, 154, 184, 174, 126, // 0x30
    120, 191, 157, 194, 170, 189, 162, 161, 150, 193, 142, 137, 171, 176, 185,
    167, // 0x40 A-O
    186, 112, 175, 192, 188, 156, 140, 143, 123, 133, 128, 147, 138, 146, 114,
    223, // 0x50 P-_
    151, 249, 216, 238, 236, 253, 227, 218, 230, 247, 135, 180, 241, 233, 246,
    244, // 0x60 a-o
    231, 139, 245, 243, 251, 235, 201, 196, 240, 214, 152, 182, 205, 181, 127,
    27, // 0x70 p-DEL
    212, 211, 210, 213, 228, 197, 169, 159, 131, 172, 105, 80, 98, 96, 97, 81, // 0x80
    207, 145, 116, 115, 144, 130, 153, 121, 107, 132, 109, 110, 124, 111, 82, 108, // 0x90
    118, 141, 113, 129, 119, 125, 165, 117, 92, 106, 83, 72, 99, 93, 65, 79, // 0xa0
    166, 237, 163, 199, 190, 225, 209, 203, 198, 217, 219, 206, 234, 248, 158, 239, // 0xb0
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, // 0xc0
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, // 0xd0
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, // 0xe0
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, // 0xf0
];

#[inline]
fn rank(lower: u8) -> u8 {
    if lower.is_ascii_lowercase() {
        BYTE_FREQUENCIES[lower as usize].max(BYTE_FREQUENCIES[ascii_swap_case(lower) as usize])
    } else {
        BYTE_FREQUENCIES[lower as usize]
    }
}

// Pick two distinct positions, rarest byte first.
fn select_rare_pair(needle_lower: &[u8]) -> (usize, usize) {
    debug_assert!(needle_lower.len() >= 2);

    let (mut first, mut second) = ((rank(needle_lower[0]), 0), (rank(needle_lower[1]), 1));
    if second.0 < first.0 {
        std::mem::swap(&mut first, &mut second);
    }
    for (i, &b) in needle_lower.iter().enumerate().skip(2) {
        let r = rank(b);
        if r < first.0 {
            second = first;
            first = (r, i);
        } else if r < second.0 {
            second = (r, i);
        }
    }
    (first.1, second.1)
}

// Search only valid starting positions. SIMD blocks and the scalar tail share the same verifier.
#[cfg(any(
    target_arch = "x86_64",
    all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    )
))]
#[inline(always)]
fn find_in_blocks<const N: usize>(
    haystack: &[u8],
    needle: &[u8],
    (first, second): (usize, usize),
    mask: impl Fn(&[u8; N], &[u8; N]) -> u32,
) -> Option<usize> {
    let starts = haystack.len() - needle.len() + 1;
    let (left, tail) = haystack[first..first + starts].as_chunks::<N>();
    let (right, _) = haystack[second..second + starts].as_chunks::<N>();
    let (left, extra) = left.as_chunks::<2>();
    let (right, other) = right.as_chunks::<2>();
    let verify = |mut bits: u64, start: usize| {
        while bits != 0 {
            let pos = start + bits.trailing_zeros() as usize;
            if eq_lowered_case(&haystack[pos..], needle) {
                return Some(pos);
            }
            bits &= bits - 1;
        }
        None
    };
    let mut start = 0;
    for ([a, b], [c, d]) in left.iter().zip(right) {
        let bits = u64::from(mask(a, c)) | (u64::from(mask(b, d)) << N);
        if let Some(pos) = verify(bits, start) {
            return Some(pos);
        }
        start += 2 * N;
    }
    if let ([a], [b]) = (extra, other)
        && let Some(pos) = verify(u64::from(mask(a, b)), start)
    {
        return Some(pos);
    }
    find_candidates(haystack, needle, first, starts - tail.len())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn find_packed_pair_avx2(haystack: &[u8], needle: &[u8], pair: (usize, usize)) -> Option<usize> {
    use core::arch::x86_64::*;
    let broadcast = |b: u8| _mm256_set1_epi8(b as i8);
    let (a, b) = (needle[pair.0], needle[pair.1]);
    let fold_a = broadcast(a ^ a.to_ascii_uppercase());
    let fold_b = broadcast(b ^ b.to_ascii_uppercase());
    let (a, b) = (broadcast(a), broadcast(b));
    find_in_blocks::<32>(haystack, needle, pair, |left, right| {
        let x = _mm256_or_si256(zerocopy::transmute!(*left), fold_a);
        let y = _mm256_or_si256(zerocopy::transmute!(*right), fold_b);
        let both = _mm256_and_si256(_mm256_cmpeq_epi8(x, a), _mm256_cmpeq_epi8(y, b));
        _mm256_movemask_epi8(both) as u32
    })
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
fn find_packed_pair_neon(haystack: &[u8], needle: &[u8], pair: (usize, usize)) -> Option<usize> {
    let (a, b) = (needle[pair.0], needle[pair.1]);
    let fold_a = a ^ a.to_ascii_uppercase();
    let fold_b = b ^ b.to_ascii_uppercase();
    find_in_blocks::<16>(
        haystack,
        needle,
        pair,
        #[inline(always)]
        |left, right| {
            let mut mask = 0;
            for i in 0..16 {
                let both = ((left[i] | fold_a) == a) & ((right[i] | fold_b) == b);
                mask |= u32::from(both) << i;
            }
            mask
        },
    )
}

#[inline]
fn find_candidates(haystack: &[u8], needle: &[u8], rare: usize, start: usize) -> Option<usize> {
    let search = &haystack[start + rare..haystack.len() - needle.len() + rare + 1];
    let byte = needle[rare];
    let matches = |&pos: &usize| eq_lowered_case(&haystack[start + pos..], needle);
    let offset = if byte.is_ascii_lowercase() {
        memchr::memchr2_iter(byte, ascii_swap_case(byte), search).find(matches)
    } else {
        memchr::memchr_iter(byte, search).find(matches)
    };
    offset.map(|pos| start + pos)
}

/// ASCII case-insensitive substring search returning the leftmost match
/// position. `needle_lower` must be pre-lowercased (ASCII).
#[doc(hidden)]
#[inline]
pub fn find(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.len() > haystack.len() {
        return None;
    }
    Finder::new(needle_lower).find(haystack)
}

pub(crate) struct Finder<'a> {
    needle: &'a [u8],
    pair: (usize, usize),
}

impl<'a> Finder<'a> {
    pub(crate) fn new(needle: &'a [u8]) -> Self {
        let pair = if needle.len() >= 2 {
            select_rare_pair(needle)
        } else {
            (0, 0)
        };
        Self { needle, pair }
    }

    pub(crate) fn needle(&self) -> &[u8] {
        self.needle
    }

    #[inline]
    pub(crate) fn find(&self, haystack: &[u8]) -> Option<usize> {
        let needle_lower = self.needle;
        let pair = self.pair;
        let n = needle_lower.len();
        if n == 0 {
            return Some(0);
        }
        if n > haystack.len() {
            return None;
        }

        if n == 1 {
            let first = needle_lower[0];
            return if first.is_ascii_lowercase() {
                memchr::memchr2(first, ascii_swap_case(first), haystack)
            } else {
                memchr::memchr(first, haystack)
            };
        }

        #[cfg(target_arch = "x86_64")]
        if haystack.len() - n >= 31 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 is available on this CPU.
            return unsafe { find_packed_pair_avx2(haystack, needle_lower, pair) };
        }
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        if haystack.len() - n >= 15 && rank(needle_lower[0]) >= 200 {
            return find_packed_pair_neon(haystack, needle_lower, pair);
        }
        find_candidates(haystack, needle_lower, pair.0, 0)
    }
}

pub fn find_case_insensitive_short(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    debug_assert!(haystack.len() < 1024);
    let mut needle_lower: SmallVec<[u8; 64]> = SmallVec::from_slice(needle);
    needle_lower.make_ascii_lowercase();

    find(haystack, &needle_lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_find(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
        if needle_lower.is_empty() {
            return Some(0);
        }
        if needle_lower.len() > haystack.len() {
            return None;
        }
        haystack
            .windows(needle_lower.len())
            .position(|w| w.eq_ignore_ascii_case(needle_lower))
    }

    #[test]
    fn basic_case_insensitive() {
        assert_eq!(find(b"Hello World", b"hello"), Some(0));
        assert_eq!(find(b"Hello World", b"world"), Some(6));
        assert_eq!(find(b"NOMORE bugs", b"nomore"), Some(0));
        assert_eq!(find(b"Hello World", b"xyz"), None);
        assert!(find(b"Hello World", b"o w").is_some());
    }

    #[test]
    fn edge_cases() {
        assert_eq!(find(b"ab", b"ab"), Some(0));
        assert_eq!(find(b"AB", b"ab"), Some(0));
        assert_eq!(find(b"a", b"ab"), None);
        assert_eq!(find(b"anything", b""), Some(0));
        assert_eq!(find(b"", b"x"), None);
        assert_eq!(find(b"xxA", b"a"), Some(2));
        assert_eq!(find(b"xx:", b":"), Some(2));
    }

    #[test]
    fn returns_leftmost_match() {
        assert_eq!(find(b"foo FOO foo", b"foo"), Some(0));
        let mut big = vec![b'.'; 300];
        big[100..103].copy_from_slice(b"FoO");
        big[200..203].copy_from_slice(b"foo");
        assert_eq!(find(&big, b"foo"), Some(100));
    }

    #[test]
    fn non_letter_bytes_do_not_case_fold() {
        // '[' (0x5B) and '{' (0x7B) differ only in bit 5 but are not letters.
        // A fold implemented as a bare `| 0x20` would falsely match these.
        assert_eq!(find(b"A[", b"a{"), None);
        assert_eq!(find(b"x@y", b"x`y"), None);
        assert_eq!(find(b"a]b", b"a}b"), None);
        assert_eq!(find(b"A{", b"a{"), Some(0));
    }

    #[test]
    fn matches_reference_on_random_inputs() {
        // Deterministic xorshift PRNG — no external deps.
        let mut state = 0x9E3779B97F4A7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        // Alphabet with letters, both-case pairs, and 0x20-differing symbols.
        let alphabet = b"aAbBzZ [{@`]}^~_0.\n";
        for _ in 0..2000 {
            let hlen = (next() % 200) as usize;
            let nlen = (next() % 8) as usize;
            let haystack: Vec<u8> = (0..hlen)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let needle: Vec<u8> = (0..nlen)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize].to_ascii_lowercase())
                .collect();

            assert_eq!(
                find(&haystack, &needle),
                reference_find(&haystack, &needle),
                "mismatch for haystack={:?} needle={:?}",
                haystack,
                needle,
            );
        }
    }

    #[test]
    fn long_haystack_simd_paths() {
        let haystack =
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaTHIS_IS_A_LONG_NEEDLE_TESTbbbbbbbbbbbbbbbbbb";
        assert_eq!(find(haystack, b"this_is_a_long_needle_test"), Some(32));
        assert_eq!(find(haystack, b"this_is_a_long_needle_testz"), None);

        // Needle >= 16 bytes exercises SIMD verify.
        let haystack2 = b"int STRUCT MUTEX *LOCK(struct mutex *lock) { return 0; }";
        assert_eq!(find(haystack2, b"struct mutex *lock"), Some(4));

        let upper_hay = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        assert_eq!(find(upper_hay, b"qrstuvwxyz0123456789a"), Some(16));
        assert_eq!(find(upper_hay, b"qrstuvwxyz01234567899"), None);

        // Needle at very end / very start.
        let end_hay = b"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxfind_me";
        assert_eq!(find(end_hay, b"find_me"), Some(end_hay.len() - 7));
        assert_eq!(find(end_hay, b"xx"), Some(0));

        // 1KB haystack with needle near the end.
        let mut big = vec![b'z'; 1024];
        big[1000..1010].copy_from_slice(b"hElLo_WoRl");
        assert_eq!(find(&big, b"hello_wo"), Some(1000));
        assert_eq!(find(&big, b"hello_world"), None);
    }

    #[test]
    fn boundary_matches_agree_with_scalar_search() {
        for len in [2, 3, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127] {
            let mut needle = vec![b'a'; len];
            needle[len - 1] = b'{';
            for start in 0..=130 {
                for trailing in [0, 1, 16, 31, 32, 63, 64] {
                    let mut hay = vec![b'A'; start + len + trailing];
                    hay[start + len - 1] = b'{';
                    assert_eq!(find(&hay, &needle), Some(start));
                    hay[start + len - 1] = b'[';
                    assert_eq!(find(&hay, &needle), None);
                }
            }
        }
        for needle in [b"q\xff".as_slice(), b"\xff\xfe", b"\0x"] {
            let mut hay = [b' '; 128];
            hay[64..66].copy_from_slice(needle);
            assert_eq!(find(&hay, needle), reference_find(&hay, needle));
        }
    }

    #[test]
    fn rare_pair_selection() {
        assert_eq!(select_rare_pair(b"q\xff"), (0, 1));
        let (i1, i2) = select_rare_pair(b"nomore");
        let ranks: Vec<u8> = b"nomore".iter().map(|&b| rank(b)).collect();
        let (r1, r2) = (ranks[i1], ranks[i2]);
        for (i, &r) in ranks.iter().enumerate() {
            if i != i1 && i != i2 {
                assert!(r1 <= r || r2 <= r, "pair ({i1},{i2}) not optimal");
            }
        }
    }
}
