#[inline(always)]
pub fn ascii_swap_case(b: u8) -> u8 {
    b ^ 0x20
}

#[inline(always)]
pub(crate) fn eq_lowered_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    haystack[..needle_lower.len()]
        .iter()
        .zip(needle_lower)
        .all(|(a, b)| a.to_ascii_lowercase() == *b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_case_toggles_letters() {
        assert_eq!(ascii_swap_case(b'n'), b'N');
        assert_eq!(ascii_swap_case(b'N'), b'n');
        assert_eq!(ascii_swap_case(b'z'), b'Z');
    }

    #[test]
    fn eq_matches_std_semantics() {
        assert!(eq_lowered_case(b"Hello", b"hello"));
        assert!(eq_lowered_case(b"HELLO WORLD", b"hello"));
        assert!(!eq_lowered_case(b"Hellp", b"hello"));
        // Non-letters must not fold: '[' (0x5B) vs '{' (0x7B) differ only in bit 5.
        assert!(!eq_lowered_case(b"A[", b"a{"));
        assert!(eq_lowered_case(b"A{", b"a{"));
        // Long inputs exercise the SIMD kernels.
        let hay = b"INT STRUCT MUTEX *LOCK(STRUCT MUTEX *LOCK) { RETURN 0; }";
        let needle: Vec<u8> = hay.iter().map(|b| b.to_ascii_lowercase()).collect();
        assert!(eq_lowered_case(hay, &needle));
        let mut bad = needle.clone();
        *bad.last_mut().unwrap() = b'!';
        assert!(!eq_lowered_case(hay, &bad));
    }
}
