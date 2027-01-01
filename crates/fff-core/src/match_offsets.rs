use smallvec::SmallVec;

// The matcher reports bytes. Include the whole UTF-8 character even for a partial hit.
pub(crate) fn byte_ranges(
    text: &str,
    positions: impl IntoIterator<Item = u32>,
) -> SmallVec<[(u32, u32); 4]> {
    let mut ranges: SmallVec<[(u32, u32); 4]> = SmallVec::new();
    for byte in positions {
        let index = byte as usize;
        if index >= text.len() {
            break;
        }
        let start = text.floor_char_boundary(index) as u32;
        let end = text.ceil_char_boundary(index + 1) as u32;
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            debug_assert!(last.0 <= start);
            last.1 = last.1.max(end);
        } else {
            ranges.push((start, end));
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_cover_chars_with_any_selected_byte() {
        for text in ["", "abcdefghij", "aé文🦀e\u{301}z", "é🦀a文bc"] {
            for mask in 0..1u32 << text.len() {
                let selected = |&i: &usize| mask & (1 << i) != 0;
                let indices = (0..text.len()).filter(selected).map(|i| i as u32);
                let mut expected: Vec<(u32, u32)> = Vec::new();
                for (i, ch) in text.char_indices() {
                    let end = i + ch.len_utf8();
                    if !(i..end).any(|j| selected(&j)) {
                        continue;
                    }
                    if let Some(last) = expected.last_mut()
                        && last.1 == i as u32
                    {
                        last.1 = end as u32;
                    } else {
                        expected.push((i as u32, end as u32));
                    }
                }
                assert_eq!(
                    byte_ranges(text, indices).as_slice(),
                    expected,
                    "{text:?}, {mask}"
                );
            }
        }
    }

    #[test]
    fn contiguous_matches_stay_inline() {
        let ranges = byte_ranges(&"x".repeat(100), 0..100);
        assert_eq!(ranges.as_slice(), &[(0, 100)]);
        assert!(!ranges.spilled());
    }

    #[test]
    fn duplicate_and_out_of_bounds_indices() {
        assert_eq!(
            byte_ranges("aé🦀", [0, 0, 1, 2, 3, 7, u32::MAX]).as_slice(),
            &[(0, 7)]
        );
        assert_eq!(byte_ranges("aé🦀", [5]).as_slice(), &[(3, 7)]);
        assert!(byte_ranges("aé🦀", [7, u32::MAX]).is_empty());
    }
}
