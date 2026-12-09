use super::bigram_filter::BIGRAM_CHUNK_FILES;
use super::{BigramFilter, BigramOverlay};
use crate::FileItem;
use regex_syntax::hir::{Hir, HirKind};
use smallvec::{SmallVec, smallvec};

const MAX_WORDS: usize = 1024;
const MAX_BITS_PER_WORD: usize = 48; // Fold up to 75% occupancy.
const _: () = assert!(BIGRAM_CHUNK_FILES * MAX_WORDS <= u32::MAX as usize);

type Keys = SmallVec<[u16; 16]>;

#[derive(Debug)]
pub(super) struct SignatureBlock {
    offsets: Vec<u32>,
    words: Vec<u64>,
}

impl SignatureBlock {
    pub(super) fn new(count: usize) -> Self {
        let mut offsets = Vec::with_capacity(count + 1);
        offsets.push(0);
        Self {
            offsets,
            words: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, content: Option<&[u8]>) {
        // Equal offsets mark unknown content. Text without any keys gets a zero word.
        if let Some(bytes) = content {
            append_signature(bytes, &mut self.words);
        }
        self.offsets.push(self.words.len() as u32);
    }

    pub(super) fn finish(mut self) -> Self {
        self.words.shrink_to_fit();
        self
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.offsets.capacity() * size_of::<u32>() + self.words.capacity() * size_of::<u64>()
    }

    fn get(&self, slot: usize) -> &[u64] {
        let Some(&end) = self.offsets.get(slot + 1) else {
            return &[];
        };
        &self.words[self.offsets[slot] as usize..end as usize]
    }
}

pub(crate) struct ContentProbe<'a> {
    files: &'a [FileItem],
    index: &'a BigramFilter,
    overlay: Option<&'a BigramOverlay>,
    alternatives: SmallVec<[Keys; 1]>,
}

impl<'a> ContentProbe<'a> {
    pub(crate) fn literals(
        files: &'a [FileItem],
        index: Option<&'a BigramFilter>,
        overlay: Option<&'a BigramOverlay>,
        literals: &[&str],
    ) -> Option<Self> {
        let index = index.filter(|i| !i.signatures.is_empty())?;
        let mut alternatives = SmallVec::new();
        for literal in literals {
            let keys: Keys = hashes(literal.as_bytes()).collect();
            if keys.is_empty() {
                return None;
            }
            alternatives.push(keys);
        }
        (!alternatives.is_empty()).then_some(Self {
            files,
            index,
            overlay,
            alternatives,
        })
    }

    pub(super) fn regex(
        files: &'a [FileItem],
        index: &'a BigramFilter,
        overlay: Option<&'a BigramOverlay>,
        hir: &Hir,
    ) -> Option<Self> {
        if index.signatures.is_empty() {
            return None;
        }
        let mut keys = Keys::new();
        required_hashes(hir, &mut keys);
        (!keys.is_empty()).then_some(Self {
            files,
            index,
            overlay,
            alternatives: smallvec![keys],
        })
    }

    pub(crate) fn rejects(&self, file: &FileItem) -> bool {
        // RankedFiles holds references into the original contiguous file table.
        let offset = std::ptr::from_ref(file)
            .addr()
            .wrapping_sub(self.files.as_ptr().addr());
        let idx = offset / std::mem::size_of::<FileItem>();
        let Some(block) = self.index.signatures.get(idx / BIGRAM_CHUNK_FILES) else {
            return false;
        };
        let bits = block.get(idx % BIGRAM_CHUNK_FILES);
        !bits.is_empty()
            && !self.alternatives.iter().any(|keys| contains(bits, keys))
            && !self.overlay.is_some_and(|o| o.has_modified(idx))
    }
}

fn contains(bits: &[u64], keys: &[u16]) -> bool {
    keys.iter()
        .all(|&key| bits[(key as usize >> 6) & (bits.len() - 1)] & (1 << (key & 63)) != 0)
}

fn append_signature(bytes: &[u8], words: &mut Vec<u64>) {
    let mut bits = [0u64; MAX_WORDS];
    // Start with two bits per input byte, rounded up to a power of two and capped at 8 KiB.
    let mut n = bytes.len().div_ceil(32).next_power_of_two().min(bits.len());
    for key in hashes(bytes) {
        bits[(key as usize >> 6) & (n - 1)] |= 1 << (key & 63);
    }

    // Folding keeps the same probe positions modulo the new table size.
    while n > 1 {
        let half = n / 2;
        let filled: u32 = (0..half)
            .map(|i| (bits[i] | bits[i + half]).count_ones())
            .sum();
        if filled as usize > half * MAX_BITS_PER_WORD {
            break;
        }
        for i in 0..half {
            bits[i] |= bits[i + half];
        }
        n = half;
    }
    words.extend_from_slice(&bits[..n]);
}

fn required_hashes(hir: &Hir, keys: &mut Keys) {
    match hir.kind() {
        HirKind::Literal(lit) => keys.extend(hashes(&lit.0)),
        HirKind::Concat(parts) => {
            for part in parts {
                required_hashes(part, keys);
            }
        }
        HirKind::Capture(c) => required_hashes(&c.sub, keys),
        HirKind::Repetition(r) if r.min > 0 => required_hashes(&r.sub, keys),
        _ => {}
    }
}

fn hashes(bytes: &[u8]) -> impl Iterator<Item = u16> + '_ {
    let mut packed = 0u32;
    let mut run = 0usize;
    bytes.iter().filter_map(move |&b| {
        packed = (packed << 8) | u32::from(b.to_ascii_lowercase());
        run = if b.is_ascii_alphanumeric() || b == b'_' {
            run + 1
        } else {
            0
        };
        if run < 4 {
            return None;
        }
        let h = packed.wrapping_mul(0x9e3779b1);
        Some(((h ^ (h >> 16)).wrapping_mul(0x85ebca6b) >> 16) as u16)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_at_three_quarters_occupancy() {
        let mut occupied = 0u64;
        let mut text = String::new();
        for i in 0..1000 {
            let token = format!("{i:04} ");
            let hash = hashes(token.as_bytes()).next().unwrap();
            let bit = 1u64 << (hash & 63);
            if occupied & bit != 0 {
                continue;
            }
            occupied |= bit;
            text.push_str(&token);
            match occupied.count_ones() {
                48 => {
                    let mut words = Vec::new();
                    append_signature(text.as_bytes(), &mut words);
                    assert_eq!(words, [occupied]);
                }
                49 => {
                    let mut words = Vec::new();
                    append_signature(text.as_bytes(), &mut words);
                    assert_eq!(words.len(), 2);
                    return;
                }
                _ => {}
            }
        }
        panic!("too few distinct hashes");
    }

    #[test]
    fn folded_signatures_keep_every_substring() {
        let text = "héllo lower_CASE09.resourcePath::HTTP_response_208!?";
        for data in [text.to_owned(), text.repeat(4096)] {
            let mut signature = Vec::new();
            append_signature(data.as_bytes(), &mut signature);
            let upper = text.to_ascii_uppercase();
            for len in 1..=upper.len() {
                for part in upper.as_bytes().windows(len) {
                    let keys: Vec<_> = hashes(part).collect();
                    assert!(contains(&signature, &keys));
                }
            }
        }
    }

    #[test]
    fn only_unchanged_indexed_files_can_be_rejected() {
        let n = BIGRAM_CHUNK_FILES;
        let files: Vec<_> = (0..n + 2)
            .map(|_| FileItem::new_raw(0, 7, 0, None, false))
            .collect();
        let mut index = super::super::BigramIndexBuilder::new(n + 1).compress(None);
        let mut first = SignatureBlock::new(n);
        first.push(Some(b"earlier"));
        first.push(Some(b"earlier"));
        for _ in 2..n {
            first.push(None);
        }
        let mut last = SignatureBlock::new(1);
        last.push(Some(b"earlier"));
        index.signatures = vec![first.finish(), last.finish()];
        let mut overlay = BigramOverlay::new(n + 1);
        overlay.modify_file(1, b"changed");
        let probe =
            ContentProbe::literals(&files, Some(&index), Some(&overlay), &["changed"]).unwrap();
        assert!(probe.rejects(&files[0]));
        assert!(files[1..n].iter().all(|file| !probe.rejects(file)));
        assert!(probe.rejects(&files[n]));
        assert!(!probe.rejects(&files[n + 1]));
        let union =
            ContentProbe::literals(&files, Some(&index), None, &["changed", "earlier"]).unwrap();
        assert!(!union.rejects(&files[0]));
        assert!(ContentProbe::literals(&files, Some(&index), None, &["changed", "x"]).is_none());
    }

    #[test]
    fn regex_probes_ignore_optional_terms_and_alternatives() {
        let files = [FileItem::new_raw(0, 14, 0, None, false)];
        let mut index = super::super::BigramIndexBuilder::new(1).compress(None);
        let mut block = SignatureBlock::new(1);
        block.push(Some(b"prefixtarget"));
        index.signatures.push(block.finish());
        let hir = regex_syntax::parse(r"prefix(absent)?(other|target)").unwrap();
        let probe = ContentProbe::regex(&files, &index, None, &hir).unwrap();
        assert!(!probe.rejects(&files[0]));
        let hir = regex_syntax::parse(r"absent|target").unwrap();
        assert!(ContentProbe::regex(&files, &index, None, &hir).is_none());
    }
}
