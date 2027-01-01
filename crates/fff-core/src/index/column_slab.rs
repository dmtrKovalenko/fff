#[cfg(unix)]
use zerocopy::FromBytes;

pub(crate) struct ColumnSlab {
    #[cfg(unix)]
    data: memmap2::MmapMut,
    #[cfg(not(unix))]
    data: Vec<u64>,
}

impl ColumnSlab {
    pub(super) fn new(len: usize) -> Option<Self> {
        #[cfg(unix)]
        // Only columns used during indexing need physical pages.
        let data = memmap2::MmapMut::map_anon(len.checked_mul(size_of::<u64>())?).ok()?;
        #[cfg(not(unix))]
        let data = {
            let mut words = Vec::new();
            words.try_reserve_exact(len).ok()?;
            words.resize(len, 0);
            words
        };
        Some(Self { data })
    }

    pub(super) fn as_mut_slice(&mut self) -> &mut [u64] {
        #[cfg(unix)]
        return <[u64]>::mut_from_bytes(&mut self.data).expect("page-aligned words");
        #[cfg(not(unix))]
        &mut self.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_zeroed_words_roundtrip() {
        assert!(ColumnSlab::new(0).unwrap().as_mut_slice().is_empty());
        let mut slab = ColumnSlab::new(10_000).unwrap();
        let slab = slab.as_mut_slice();
        assert_eq!(slab.len(), 10_000);
        assert!(slab.iter().all(|&w| w == 0));
        slab[9_999] = 7;
        slab[3] = 5;
        assert_eq!(&slab[..4], &[0, 0, 0, 5]);
        assert_eq!(slab[9_999], 7);
    }

    #[test]
    fn unmappable_size_is_none_not_a_panic() {
        let max_words = isize::MAX as usize / size_of::<u64>();
        assert!(ColumnSlab::new(max_words + 1).is_none());
        assert!(ColumnSlab::new(usize::MAX).is_none());
    }
}
