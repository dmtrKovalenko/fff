use ahash::AHashMap;
use parking_lot::Mutex;
use rayon::iter::{IntoParallelRefIterator, ParallelBridge, ParallelIterator};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

#[cfg(test)]
use crate::FileItem;
use crate::index::ColumnSlab;
use crate::types::file_io::ScanFile;

/// Maximum number of distinct bigrams tracked in the inverted index.
/// 95 printable ASCII chars (32..=126) after lowercasing → ~70 distinct → 4900 possible.
/// We cap at 5000 to cover all printable bigrams with margin.
/// 5000 columns × 62.5KB (500k files) = 305MB. For 50k files: 30MB.
const MAX_BIGRAM_COLUMNS: usize = 5000;

/// Sentinel value: bigram has no allocated column.
const NO_COLUMN: u16 = u16::MAX;

/// Bigram keys only ever pair printable bytes (32..=126) which is 95 ^ 2
pub const BIGRAM_KEY_SLOTS: usize = 95 * 95;

// Slot in the compact lookup for a printable bigram key.
#[inline(always)]
fn key_slot(key: u16) -> usize {
    let [first, second] = key.to_be_bytes();
    pair_slot(first as usize, second as usize)
}

#[inline(always)]
fn pair_slot(hi: usize, lo: usize) -> usize {
    debug_assert!((32..=126).contains(&hi) && (32..=126).contains(&lo));
    (hi - 32) * 95 + (lo - 32)
}

// Normalized bytes are 0 or 32..=126, so the largest one, `~`, sets the width.
const SEEN_BYTE_BITS: u32 = u8::BITS - b'~'.leading_zeros();
const SEEN_BYTE_MASK: usize = (1 << SEEN_BYTE_BITS) - 1;
// One bit per normalized pair: 2^14 bits = 256 × u64 = 2 KiB per scratch bitmap.
const SEEN_KEYS: usize = 1 << (2 * SEEN_BYTE_BITS);
const SEEN_WORDS: usize = SEEN_KEYS / u64::BITS as usize;
// Bitmap words that share one leading byte.
const SEEN_WORDS_PER_BYTE: usize = SEEN_WORDS >> SEEN_BYTE_BITS;

#[inline(always)]
fn seen_key(hi: u8, lo: u8) -> usize {
    (hi as usize) << SEEN_BYTE_BITS | lo as usize
}

#[inline(always)]
fn seen_key_slot(key: usize) -> usize {
    pair_slot(key >> SEEN_BYTE_BITS, key & SEEN_BYTE_MASK)
}

// Avoid waking the pool for indexes smaller than 512 KiB.
const PARALLEL_ENCODE_MIN_WORDS: usize = 1 << 16;

const LONG_CONTENT_MIN_LEN: usize = 640;
const BYTE_TABLE_MIN_LEN: usize = 16 * 1024;

type Seen = [u64; SEEN_WORDS];

enum Pairs<'a> {
    Direct(&'a [u8], &'a [u8]),
    Bitmap(&'a Seen),
}

const NORMALIZED: [u8; 256] = {
    let mut table = [0; 256];
    let mut i = b' ';
    while i <= b'~' {
        table[i as usize] = i.to_ascii_lowercase();
        i += 1;
    }
    table
};

// Each normalized byte has a two-word row when first in a pair and a single bit when second.
const PAIR_BITS: [(u64, u8, u8); 256] = {
    let mut table = [(0, 0, 0); 256];
    let mut i = b' ';
    while i <= b'~' {
        let b = NORMALIZED[i as usize];
        table[i as usize] = (1 << (b & 63), b << 1, b >> 6);
        i += 1;
    }
    table
};

#[inline]
fn normalize(byte: u8) -> u8 {
    NORMALIZED[byte as usize] & SEEN_BYTE_MASK as u8
}

#[inline]
pub(super) fn normalized_key(a: u8, b: u8) -> Option<u16> {
    let (a, b) = (normalize(a), normalize(b));
    (a != 0 && b != 0).then_some(u16::from_be_bytes([a, b]))
}

// Marking pairs with bytes avoids two read-modify-writes per input byte.
// Keep the 32 KiB of scratch space off the stack for smaller files.
#[inline(never)]
fn marked_pairs(bytes: &[u8]) -> (Seen, Seen) {
    let mut adjacent = [0u8; SEEN_KEYS];
    let mut skipped = [0u8; SEEN_KEYS];
    let (mut prev, mut last) = (0, 0);
    for &byte in bytes {
        let col = usize::from(normalize(byte));
        adjacent[last | col] = 1;
        skipped[prev | col] = 1;
        prev = last;
        last = col << SEEN_BYTE_BITS;
    }
    let pack = |table: &[u8; SEEN_KEYS]| {
        let mut words = [0; SEEN_WORDS];
        let groups = table.as_chunks::<8>().0.as_chunks::<8>().0;
        for (i, group) in groups
            .iter()
            .enumerate()
            .skip(b' ' as usize * SEEN_WORDS_PER_BYTE)
        {
            // Each byte is zero or one. Gather the eight low bits into the high byte.
            words[i] = u64::from_le_bytes(group.map(|bytes| {
                (u64::from_le_bytes(bytes).wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
            }));
            if i.is_multiple_of(SEEN_WORDS_PER_BYTE) {
                // Column zero represents a non-printable second byte.
                words[i] &= !1;
            }
        }
        words
    };
    (pack(&adjacent), pack(&skipped))
}

#[inline]
fn with_pairs(bytes: &[u8], visit: impl FnOnce(Pairs<'_>, Pairs<'_>)) {
    // On short files, setting a bit twice is cheaper than tracking duplicates.
    if bytes.len() < LONG_CONTENT_MIN_LEN {
        return visit(
            Pairs::Direct(bytes, &bytes[1..]),
            Pairs::Direct(bytes, &bytes[2..]),
        );
    }
    if bytes.len() >= BYTE_TABLE_MIN_LEN {
        let (adjacent, skipped) = marked_pairs(bytes);
        return visit(Pairs::Bitmap(&adjacent), Pairs::Bitmap(&skipped));
    }
    let mut adjacent = [0; SEEN_WORDS];
    let mut skipped = [0; SEEN_WORDS];
    let (mut prev, mut last) = (0, 0);
    for &byte in bytes {
        let (bit, row, word) = PAIR_BITS[byte as usize];
        adjacent[usize::from(last | word)] |= bit;
        skipped[usize::from(prev | word)] |= bit;
        prev = last;
        last = row;
    }
    visit(Pairs::Bitmap(&adjacent), Pairs::Bitmap(&skipped));
}

/// Builds dense bigram columns from files read in parallel.
pub struct BigramIndexBuilder {
    // Use bitmap keys directly while building. Only the final index needs compact slots.
    lookup: Box<[AtomicU16; SEEN_KEYS]>,
    // Allocate on first use. A failed mapping disables prefiltering.
    col_data: OnceLock<Option<Mutex<ColumnSlab>>>,
    // Compact lookup slots in slab order.
    slots: Mutex<Vec<usize>>,
    words: usize,
    file_count: usize,
    populated: AtomicUsize,
}

impl BigramIndexBuilder {
    pub fn new(file_count: usize) -> Self {
        let words = file_count.div_ceil(64);
        Self {
            lookup: Box::new([const { AtomicU16::new(NO_COLUMN) }; SEEN_KEYS]),
            col_data: OnceLock::new(),
            slots: Mutex::new(Vec::with_capacity(MAX_BIGRAM_COLUMNS)),
            words,
            file_count,
            populated: AtomicUsize::new(0),
        }
    }

    #[inline(always)]
    fn slab(&self) -> Option<&Mutex<ColumnSlab>> {
        self.col_data
            .get_or_init(|| {
                let words = MAX_BIGRAM_COLUMNS.checked_mul(self.words)?;
                let slab = ColumnSlab::new(words);
                if slab.is_none() {
                    tracing::warn!(
                        bytes = words.saturating_mul(8),
                        "bigram slab allocation refused by the OS; content index disabled"
                    );
                }
                slab.map(Mutex::new)
            })
            .as_ref()
    }

    #[inline]
    fn get_or_alloc_column(&self, key: usize) -> u16 {
        let slot = key & (SEEN_KEYS - 1);
        let current = self.lookup[slot].load(Ordering::Relaxed);
        if current != NO_COLUMN {
            return current;
        }
        self.allocate_column(slot)
    }

    #[cold]
    fn allocate_column(&self, slot: usize) -> u16 {
        let mut slots = self.slots.lock();
        let current = self.lookup[slot].load(Ordering::Relaxed);
        if current != NO_COLUMN {
            return current;
        }
        if slots.len() == MAX_BIGRAM_COLUMNS {
            return NO_COLUMN;
        }
        let column = slots.len() as u16;
        slots.push(seen_key_slot(slot));
        self.lookup[slot].store(column, Ordering::Relaxed);
        column
    }

    #[cfg(test)]
    fn column_bitset(&self, col: u16) -> Vec<u64> {
        let start = col as usize * self.words;
        self.slab().expect("slab").lock().as_mut_slice()[start..start + self.words].to_vec()
    }

    #[doc(hidden)]
    pub fn add_file_content(&self, skip_builder: &Self, file_idx: usize, content: &[u8]) {
        if content.len() < 2 || file_idx >= self.file_count || file_idx >= skip_builder.file_count {
            return;
        }
        let (Some(consec), Some(skip)) = (self.slab(), skip_builder.slab()) else {
            return;
        };
        with_pairs(content, |adjacent, skipped| {
            self.record_pairs(adjacent, file_idx, consec.lock().as_mut_slice(), self.words);
            skip_builder.record_pairs(
                skipped,
                file_idx,
                skip.lock().as_mut_slice(),
                skip_builder.words,
            );
        });
        self.populated.fetch_add(1, Ordering::Relaxed);
        skip_builder.populated.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    fn record_pairs(&self, pairs: Pairs<'_>, file_idx: usize, data: &mut [u64], words: usize) {
        let word_idx = file_idx / 64;
        let bit_mask = 1u64 << (file_idx % 64);
        let mut record = |key| {
            let col = self.get_or_alloc_column(key);
            if col != NO_COLUMN {
                data[col as usize * words + word_idx] |= bit_mask;
            }
        };
        let seen = match pairs {
            Pairs::Bitmap(seen) => seen,
            Pairs::Direct(first, second) => {
                for (&hi, &lo) in first.iter().zip(second) {
                    let (hi, lo) = (normalize(hi), normalize(lo));
                    if hi != 0 && lo != 0 {
                        record(seen_key(hi, lo));
                    }
                }
                return;
            }
        };
        // Non-printable leading bytes use row zero. The first printable row is the space.
        const START: usize = b' ' as usize * SEEN_WORDS_PER_BYTE / 8;
        for (blk, block) in seen.as_chunks::<8>().0.iter().enumerate().skip(START) {
            if block.iter().fold(0u64, |a, &w| a | w) == 0 {
                continue;
            }
            for (j, &word) in block.iter().enumerate() {
                let mut bits = word;
                while bits != 0 {
                    let key = (blk * 8 + j) << 6 | bits.trailing_zeros() as usize;
                    bits = clear_lowest_set_bit(bits);
                    record(key);
                }
            }
        }
    }

    fn flush_chunk(&self, chunk: &[u64], base_idx: usize, len: usize, slab: &Mutex<ColumnSlab>) {
        let mut slab = slab.lock();
        let data = slab.as_mut_slice();
        let words = len.div_ceil(64);
        for (col, bits) in chunk.as_chunks::<CHUNK_WORDS>().0.iter().enumerate() {
            if bits.iter().all(|&word| word == 0) {
                continue;
            }
            let start = col * self.words + base_idx / 64;
            data[start..start + words].copy_from_slice(&bits[..words]);
        }
    }

    pub fn is_ready(&self) -> bool {
        self.populated.load(Ordering::Relaxed) > 0
    }

    pub fn columns_used(&self) -> u16 {
        self.slots.lock().len() as u16
    }

    /// Store rare columns as gap lists. Drop columns below the requested density
    /// and those present in at least 90% of the indexed files.
    #[inline(always)]
    pub fn compress(self, min_density_pct: Option<u32>) -> BigramFilter {
        self.compress_in_pool(min_density_pct, &crate::parallelism::BACKGROUND_THREAD_POOL)
    }

    fn compress_in_pool(
        self,
        min_density_pct: Option<u32>,
        pool: &rayon::ThreadPool,
    ) -> BigramFilter {
        let words = self.words;
        let file_count = self.file_count;
        let populated = self.populated.into_inner();
        let mut lookup = vec![NO_COLUMN; BIGRAM_KEY_SLOTS];
        let Some(slab) = self
            .col_data
            .into_inner()
            .flatten()
            .filter(|_| populated > 0)
        else {
            return BigramFilter::new(lookup, Vec::new(), 0, words, file_count, 0);
        };
        let mut slab = slab.into_inner();
        let data: &[u64] = slab.as_mut_slice();
        let dense_bytes = words * size_of::<u64>();
        let slots = self.slots.into_inner();
        let mut rare_keys = vec![0u64; BIGRAM_KEY_SLOTS.div_ceil(64)];
        struct Column<'a> {
            slot: usize,
            bits: &'a [u64],
            rare: bool,
            sparse: Option<Vec<u8>>,
        }
        let total = populated as u128;
        let density = total * u128::from(min_density_pct.unwrap_or(0))..total * 90;
        let encode = |(index, &slot): (usize, &usize)| {
            let start = index * words;
            let bits = &data[start..start + words];
            let count = bits.iter().map(|w| w.count_ones() as usize).sum::<usize>();
            if !density.contains(&(count as u128 * 100)) {
                return None;
            }
            let rare = min_density_pct.is_none() && count * 4 < dense_bytes;
            // Each gap needs at least one byte. Keep a list only if it beats the bitset.
            let sparse = (count < dense_bytes)
                .then(|| {
                    let mut out = Vec::with_capacity(count + 8);
                    encode_sparse_column(bits, &mut out);
                    out
                })
                .filter(|bytes| bytes.len() < dense_bytes);
            Some(Column {
                slot,
                bits,
                rare,
                sparse,
            })
        };
        let columns: Vec<_> = if slots.len() * words < PARALLEL_ENCODE_MIN_WORDS {
            slots.iter().enumerate().filter_map(encode).collect()
        } else {
            use rayon::iter::IndexedParallelIterator;
            pool.install(|| {
                slots
                    .par_iter()
                    .enumerate()
                    .with_min_len(64)
                    .filter_map(encode)
                    .collect()
            })
        };
        let dense_count = columns.iter().filter(|col| col.sparse.is_none()).count();
        let sparse_bytes = columns
            .iter()
            .filter_map(|col| col.sparse.as_ref())
            .map(Vec::len)
            .sum();
        let mut dense_data = Vec::new();
        let mut sparse_data = Vec::new();
        if sparse_bytes > u32::MAX as usize
            || dense_data.try_reserve_exact(dense_count * words).is_err()
            || sparse_data.try_reserve_exact(sparse_bytes).is_err()
        {
            return BigramFilter::new(lookup, Vec::new(), 0, words, file_count, 0);
        }
        let mut next_dense = 0;
        let mut sparse_offsets = vec![0];
        for column in columns {
            let slot = column.slot;
            if column.rare {
                rare_keys[slot / 64] |= 1 << (slot % 64);
            }
            if let Some(bytes) = column.sparse {
                lookup[slot] = (dense_count + sparse_offsets.len() - 1) as u16;
                sparse_data.extend_from_slice(&bytes);
                sparse_offsets.push(sparse_data.len() as u32);
            } else {
                lookup[slot] = next_dense as u16;
                dense_data.extend_from_slice(column.bits);
                next_dense += 1;
            }
        }
        BigramFilter {
            rare_keys,
            lookup,
            dense_data,
            dense_count,
            sparse_offsets,
            sparse_data,
            words,
            file_count,
            populated,
            skip_index: None,
            incomplete: Box::default(),
        }
    }
}

#[inline]
pub(crate) fn clear_lowest_set_bit(bits: u64) -> u64 {
    let rest = bits & (bits - 1);
    debug_assert!(rest.trailing_zeros() > bits.trailing_zeros());
    rest
}

// Append the set bit positions of `bitset` as LEB128 gaps.
fn encode_sparse_column(bitset: &[u64], out: &mut Vec<u8>) {
    let mut prev = 0usize;
    for (w, &word) in bitset.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let pos = w * 64 + bits.trailing_zeros() as usize;
            bits = clear_lowest_set_bit(bits);
            let mut gap = pos - prev;
            prev = pos;
            while gap >= 0x80 {
                out.push((gap as u8) | 0x80);
                gap >>= 7;
            }
            out.push(gap as u8);
        }
    }
}

// `result &= column` for a sparse column: sorted positions are merged in one
// pass, zeroing every word the column leaves untouched.
fn and_sparse_column(result: &mut [u64], data: &[u8]) {
    let mut word = 0usize;
    let mut mask = 0u64;
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        let mut gap = 0usize;
        let mut shift = 0;
        loop {
            let b = data[i];
            i += 1;
            gap |= ((b & 0x7F) as usize) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        pos += gap;
        let w = pos >> 6;
        if w != word {
            if word < result.len() {
                result[word] &= mask;
            }
            let end = w.min(result.len());
            result[(word + 1).min(end)..end].fill(0);
            word = w;
            mask = 0;
        }
        mask |= 1u64 << (pos & 63);
    }
    if word < result.len() {
        result[word] &= mask;
        result[word + 1..].fill(0);
    }
}

/// One bigram column: a stride-`words` dense bitset or a varint gap list.
pub(crate) enum ColumnRef<'a> {
    Dense(&'a [u64]),
    Sparse(&'a [u8]),
}

/// Inverted bigram index for adjacent and optional stride-two byte pairs.
#[derive(Debug)]
pub struct BigramFilter {
    lookup: Vec<u16>,
    rare_keys: Vec<u64>,
    /// Flat buffer of all dense column data laid out at fixed stride `words`.
    /// Column `i` starts at `i * words`.
    dense_data: Vec<u64>,
    dense_count: usize,
    /// Sparse columns are numbered after the dense ones: column `dense_count + i`
    /// lives at `sparse_data[sparse_offsets[i]..sparse_offsets[i + 1]]`.
    sparse_offsets: Vec<u32>,
    sparse_data: Vec<u8>,
    words: usize,
    file_count: usize,
    populated: usize,
    /// Optional skip-1 bigram index (stride 2). Built from character pairs
    /// at distance 2, e.g. "ABCDE" → (A,C),(B,D),(C,E). ANDead with the
    /// consecutive bigram candidates during query to dramatically reduce
    /// false positives.
    skip_index: Option<Box<BigramFilter>>,
    pub(crate) incomplete: Box<[(usize, u64)]>,
}

// This loop auto-vectorizes for equal-length bitsets.
#[inline]
fn bitset_and(result: &mut [u64], bitset: &[u64]) {
    result
        .iter_mut()
        .zip(bitset.iter())
        .for_each(|(r, b)| *r &= *b);
}

impl BigramFilter {
    /// AND the posting lists for all query bigrams (consecutive + skip).
    /// Returns None if no query bigrams are tracked.
    pub fn query(&self, pattern: &[u8]) -> Option<Vec<u64>> {
        if pattern.len() < 2 {
            return None;
        }

        let mut result = None;
        let adjacent = std::iter::once((self, 1));
        let skipped = self.skip_index().map(|index| (index, 2));
        for (index, stride) in adjacent.chain(skipped) {
            let words = self.words.min(index.words);
            for (&a, &b) in pattern.iter().zip(pattern.iter().skip(stride)) {
                let Some(key) = normalized_key(a, b) else {
                    continue;
                };
                if let Some(column) = index.column_ref(key) {
                    // Common or untracked pairs do not need a candidate allocation.
                    let bits = result.get_or_insert_with(|| vec![u64::MAX; self.words]);
                    Self::and_column(&mut bits[..words], column);
                }
            }
        }

        let mut result = result?;
        if !self.file_count.is_multiple_of(64) {
            result[self.words - 1] &= (1u64 << (self.file_count % 64)) - 1;
        }
        self.include_incomplete(&mut result);
        Some(result)
    }

    pub(super) fn include_incomplete(&self, candidates: &mut [u64]) {
        for &(idx, _) in &self.incomplete {
            candidates[idx / 64] |= 1u64 << (idx % 64);
        }
    }

    /// Resolve a bigram key to its stored column, if the index kept one.
    #[inline]
    pub(crate) fn column_ref(&self, key: u16) -> Option<ColumnRef<'_>> {
        let col = self.column(key);
        if col == NO_COLUMN {
            return None;
        }
        let col = col as usize;
        if col < self.dense_count {
            let offset = col * self.words;
            self.dense_data
                .get(offset..offset + self.words)
                .map(ColumnRef::Dense)
        } else {
            let i = col - self.dense_count;
            let start = *self.sparse_offsets.get(i)? as usize;
            let end = *self.sparse_offsets.get(i + 1)? as usize;
            self.sparse_data.get(start..end).map(ColumnRef::Sparse)
        }
    }

    #[inline]
    pub(crate) fn and_column(result: &mut [u64], col: ColumnRef<'_>) {
        match col {
            ColumnRef::Dense(bits) => bitset_and(result, bits),
            ColumnRef::Sparse(data) => and_sparse_column(result, data),
        }
    }

    // Keep the original probe set for fuzzy search. A rare pair might be the intended typo.
    pub(crate) fn common_column_bitset(&self, key: u16) -> Option<std::borrow::Cow<'_, [u64]>> {
        if self.column(key) == NO_COLUMN {
            return None;
        }
        let slot = key_slot(key);
        if self.rare_keys[slot / 64] & (1 << (slot % 64)) != 0 {
            return None;
        }
        self.column_bitset(key)
    }

    /// Column as a materialized bitset (borrowed for dense, decoded for sparse).
    pub(crate) fn column_bitset(&self, key: u16) -> Option<std::borrow::Cow<'_, [u64]>> {
        Some(match self.column_ref(key)? {
            ColumnRef::Dense(bits) => std::borrow::Cow::Borrowed(bits),
            ColumnRef::Sparse(data) => {
                let mut bits = vec![u64::MAX; self.words];
                and_sparse_column(&mut bits, data);
                std::borrow::Cow::Owned(bits)
            }
        })
    }

    /// Attach a skip-1 bigram index for tighter candidate filtering.
    pub fn set_skip_index(&mut self, skip: BigramFilter) {
        self.skip_index = Some(Box::new(skip));
    }

    #[inline]
    pub fn is_candidate(candidates: &[u64], file_idx: usize) -> bool {
        let word = file_idx / 64;
        let bit = file_idx % 64;
        word < candidates.len() && candidates[word] & (1u64 << bit) != 0
    }

    pub fn count_candidates(candidates: &[u64]) -> usize {
        candidates.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn is_ready(&self) -> bool {
        self.populated > 0
    }

    pub fn file_count(&self) -> usize {
        self.file_count
    }

    pub fn columns_used(&self) -> usize {
        self.dense_count + self.sparse_count()
    }

    /// Number of columns stored as varint gap lists.
    pub fn sparse_count(&self) -> usize {
        self.sparse_offsets.len().saturating_sub(1)
    }

    /// Bytes held by the sparse (gap-encoded) columns.
    pub fn sparse_bytes(&self) -> usize {
        self.sparse_data.len() + self.sparse_offsets.len() * std::mem::size_of::<u32>()
    }

    /// Total heap bytes used by this index (lookup + dense + sparse + skip).
    pub fn heap_bytes(&self) -> usize {
        let lookup_bytes = self.lookup.len() * std::mem::size_of::<u16>();
        let dense_bytes = self.dense_data.len() * std::mem::size_of::<u64>();
        let skip_bytes = self.skip_index.as_ref().map_or(0, |s| s.heap_bytes());
        lookup_bytes
            + self.rare_keys.len() * 8
            + dense_bytes
            + self.sparse_bytes()
            + skip_bytes
            + std::mem::size_of_val(self.incomplete.as_ref())
    }

    /// Check whether a bigram key is present in this index.
    pub fn has_key(&self, key: u16) -> bool {
        self.column(key) != NO_COLUMN
    }

    /// Dense column for a printable bigram key, or `u16::MAX` when absent.
    #[inline]
    pub fn column(&self, key: u16) -> u16 {
        let [first, second] = key.to_be_bytes();
        if !(32..=126).contains(&first) || !(32..=126).contains(&second) {
            return NO_COLUMN;
        }
        self.lookup[key_slot(key)]
    }

    /// Compact lookup table: [`BIGRAM_KEY_SLOTS`] entries mapping printable
    /// bigram slots (see [`Self::column`]) to column index.
    pub fn lookup(&self) -> &[u16] {
        &self.lookup
    }

    /// Flat dense bitset data at fixed stride `words`.
    pub fn dense_data(&self) -> &[u64] {
        &self.dense_data
    }

    /// Number of u64 words per column (= ceil(file_count / 64)).
    pub fn words(&self) -> usize {
        self.words
    }

    /// Number of dense columns retained after compression.
    pub fn dense_count(&self) -> usize {
        self.dense_count
    }

    /// Number of files that contributed content to the index.
    pub fn populated(&self) -> usize {
        self.populated
    }

    /// Reference to the optional skip-1 bigram sub-index.
    pub fn skip_index(&self) -> Option<&BigramFilter> {
        self.skip_index.as_deref()
    }

    /// Create a new bigram filter from the internal data
    pub fn new(
        lookup: Vec<u16>,
        dense_data: Vec<u64>,
        dense_count: usize,
        words: usize,
        file_count: usize,
        populated: usize,
    ) -> Self {
        Self {
            lookup,
            rare_keys: vec![0; BIGRAM_KEY_SLOTS.div_ceil(64)],
            dense_data,
            dense_count,
            sparse_offsets: vec![0],
            sparse_data: Vec::new(),
            words,
            file_count,
            populated,
            skip_index: None,
            incomplete: Box::default(),
        }
    }
}

pub fn extract_bigrams(content: &[u8]) -> Vec<u16> {
    let mut seen = [0u64; SEEN_WORDS];
    let mut bigrams = Vec::new();
    let mut last = 0;
    for &byte in content {
        let (bit, row, word) = PAIR_BITS[byte as usize];
        let bits = &mut seen[usize::from(last | word)];
        // A non-printable byte has both row and bit zero.
        if last != 0 && *bits & bit != bit {
            *bits |= bit;
            bigrams.push(u16::from_be_bytes([last >> 1, row >> 1]));
        }
        last = row;
    }
    bigrams
}

/// Modified and added files store their own bigram sets. Deleted files are
/// tombstoned in a bitset so they can be excluded from base query results.
/// This overlay is updated by the background watcher on every file event
/// and cleared when the base index is rebuilt.
#[derive(Debug)]
pub struct BigramOverlay {
    // None bypasses filtering when a changed file could not be indexed in full.
    modified: AHashMap<usize, Option<Vec<u16>>>,

    /// Tombstone bitset — one bit per base file. Set bits are excluded
    /// from base query results.
    tombstones: Vec<u64>,

    /// Original files count this overlay was created for.
    base_file_count: usize,
}

impl BigramOverlay {
    pub(crate) fn new(base_file_count: usize) -> Self {
        let words = base_file_count.div_ceil(64);
        Self {
            modified: AHashMap::new(),
            tombstones: vec![0u64; words],
            base_file_count,
        }
    }

    pub(crate) fn has_modified(&self, idx: usize) -> bool {
        self.modified.contains_key(&idx)
    }

    pub(crate) fn set_modified(&mut self, file_idx: usize, bigrams: Option<Vec<u16>>) {
        self.modified.insert(file_idx, bigrams);
    }

    #[cfg(test)]
    pub(crate) fn modify_file(&mut self, file_idx: usize, content: &[u8]) {
        self.set_modified(file_idx, Some(extract_bigrams(content)));
    }

    pub(crate) fn delete_file(&mut self, file_idx: usize) {
        if file_idx < self.base_file_count {
            let word = file_idx / 64;
            self.tombstones[word] |= 1u64 << (file_idx % 64);
        }
        self.modified.remove(&file_idx);
    }

    pub(crate) fn query_modified(&self, pattern: &[u8]) -> impl Iterator<Item = usize> {
        let required = if self.modified.is_empty() {
            Vec::new()
        } else {
            extract_bigrams(pattern)
        };
        self.modified.iter().filter_map(move |(&idx, bigrams)| {
            bigrams
                .as_ref()
                .is_none_or(|keys| required.iter().all(|key| keys.contains(key)))
                .then_some(idx)
        })
    }

    /// Number of base files this overlay was created for.
    pub(crate) fn base_file_count(&self) -> usize {
        self.base_file_count
    }

    /// Get the tombstone bitset for clearing base candidates.
    pub(crate) fn tombstones(&self) -> &[u64] {
        &self.tombstones
    }

    /// Get all modified file indices (for conservative overlay merging when
    /// we can't extract precise bigrams, e.g. regex patterns).
    pub(crate) fn modified_indices(&self) -> impl Iterator<Item = usize> {
        self.modified.keys().copied()
    }
}

const CHUNK_WORDS: usize = 4;
pub(super) const BIGRAM_CHUNK_FILES: usize = CHUNK_WORDS * 64;

/// Sparse-column cutoff for the skip-1 sub-index. Rare skip columns add
/// little filtering power but ~25-30% of index memory, so we drop
/// anything appearing in < 12 % of populated files.
pub(crate) const SKIP_INDEX_MIN_DENSITY_PCT: u32 = 12;

#[tracing::instrument(skip_all, name = "Building Bigram Index", level = tracing::Level::DEBUG)]
pub(crate) fn build_bigram_index(
    files: &mut [ScanFile],
    base_path: &std::path::Path,
    arena: crate::simd_path::ArenaView,
    pool: &rayon::ThreadPool,
    follow_symlinks: bool,
) -> BigramFilter {
    let builder = BigramIndexBuilder::new(files.len());
    let skip_builder = BigramIndexBuilder::new(files.len());

    #[cfg(unix)]
    let base_dir = std::fs::File::open(base_path).ok();
    #[cfg(not(unix))]
    let base_dir = None;
    // Assign whole chunks to workers so each can reuse its read buffer and column words.
    let incomplete = pool.install(|| {
        files
            .chunks_mut(BIGRAM_CHUNK_FILES)
            .enumerate()
            .par_bridge()
            .map_init(
                || (Vec::new(), Vec::new(), Vec::new()),
                |(buf, consec, skip), (chunk_idx, chunk)| {
                    let base_idx = chunk_idx * BIGRAM_CHUNK_FILES;
                    for bits in [&mut *consec, &mut *skip] {
                        bits.clear();
                        bits.resize(MAX_BIGRAM_COLUMNS * CHUNK_WORDS, 0);
                    }
                    let mut incomplete = Vec::new();
                    let mut populated = 0;
                    for (offset, file) in chunk.iter_mut().enumerate() {
                        if file.size == 0 {
                            continue;
                        }

                        let bytes = match file.read_for_index(
                            base_path,
                            arena,
                            base_dir.as_ref(),
                            follow_symlinks,
                            buf,
                        ) {
                            Ok(bytes) => bytes,
                            Err(size) => {
                                incomplete.push((base_idx + offset, size));
                                continue;
                            }
                        };
                        let binary = crate::types::detect_binary_content(bytes);
                        if !binary && bytes.len() >= 2 {
                            with_pairs(bytes, |adjacent, skipped| {
                                builder.record_pairs(adjacent, offset, consec, CHUNK_WORDS);
                                skip_builder.record_pairs(skipped, offset, skip, CHUNK_WORDS);
                            });
                            populated += 1;
                        }
                        file.detected_binary = binary;
                    }
                    if populated != 0
                        && let (Some(consec_base), Some(skip_base)) =
                            (builder.slab(), skip_builder.slab())
                    {
                        builder.flush_chunk(consec, base_idx, chunk.len(), consec_base);
                        skip_builder.flush_chunk(skip, base_idx, chunk.len(), skip_base);
                        builder.populated.fetch_add(populated, Ordering::Relaxed);
                        skip_builder
                            .populated
                            .fetch_add(populated, Ordering::Relaxed);
                    }
                    incomplete
                },
            )
            .flatten_iter()
            .collect::<Vec<_>>()
    });

    drop(base_dir);

    // Release the more selective skip builder before allocating the main dense columns.
    let skip_index = skip_builder.compress_in_pool(Some(SKIP_INDEX_MIN_DENSITY_PCT), pool);
    let mut index = builder.compress_in_pool(None, pool);
    index.set_skip_index(skip_index);
    index.incomplete = incomplete.into_boxed_slice();

    index
}

#[tracing::instrument(skip_all, name = "Sniffing Large Files Binary", level = tracing::Level::DEBUG)]
pub(crate) fn sniff_binary_for_non_indexable(
    files: &mut [ScanFile],
    base_path: &std::path::Path,
    arena: crate::simd_path::ArenaView,
    follow_symlinks: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) {
    // Non-indexable files are few in a typical repo, so a serial pass with a
    // single reused chunk buffer beats spinning up the thread pool.
    let mut path_buf = [0u8; crate::simd_path::PATH_BUF_SIZE];
    #[cfg(unix)]
    let base_dir = std::fs::File::open(base_path).ok();
    #[cfg(not(unix))]
    let base_dir = None;
    let mut chunk = vec![0u8; crate::types::BINARY_CLASSIFICATION_CHUNK_SIZE];
    use std::sync::atomic::Ordering;

    for (i, file) in files.iter_mut().enumerate() {
        // check every 256 files to avoid useless work
        if (i & 0xFF) == 0 && cancelled.load(Ordering::Acquire) {
            return;
        }

        if !file.needs_binary_check() {
            continue;
        }

        if let Some(handle) = file.path.open_for_search(
            arena,
            base_path,
            base_dir.as_ref(),
            follow_symlinks,
            &mut path_buf,
        ) {
            file.detected_binary = crate::types::file_io::is_binary(handle, &mut chunk, Some(file));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sparse_roundtrip(bitset: &[u64]) {
        let mut data = Vec::new();
        encode_sparse_column(bitset, &mut data);
        let mut got = vec![u64::MAX; bitset.len()];
        and_sparse_column(&mut got, &data);
        assert_eq!(got, bitset);

        // AND semantics against an arbitrary partner bitset
        let partner: Vec<u64> = (0..bitset.len() as u64)
            .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x5555_5555_5555_5555)
            .collect();
        let expected: Vec<u64> = partner.iter().zip(bitset).map(|(a, b)| a & b).collect();
        // The skip index may cover more words than the candidate bitmap.
        for len in 0..=bitset.len() {
            let mut anded = partner[..len].to_vec();
            and_sparse_column(&mut anded, &data);
            assert_eq!(anded, expected[..len]);
        }
    }

    #[test]
    fn rare_bigrams_reject_absent_queries_without_losing_matches() {
        let builder = BigramIndexBuilder::new(4096);
        let skip = BigramIndexBuilder::new(4096);
        for file_idx in 0..4096 {
            let content: &[u8] = match file_idx {
                31 => b"marker Qq blah",
                500 => b"marker qz blah",
                1000 => b"marker zy blah",
                3000 => b"marker yx blah",
                _ => b"ordinary content",
            };
            builder.add_file_content(&skip, file_idx, content);
        }
        let index = builder.compress(None);
        let absent = index.query(b"Qqzyx").expect("rare bigrams retained");
        assert_eq!(BigramFilter::count_candidates(&absent), 0);
        let present = index.query(b"qq").unwrap();
        assert_eq!(BigramFilter::count_candidates(&present), 1);
        assert!(BigramFilter::is_candidate(&present, 31));
        assert!(index.common_column_bitset(key(b'q', b'q')).is_none());
        assert!(index.sparse_count() > 0);
        assert!(!skip.compress(Some(12)).has_key(key(b'q', b' ')));
    }

    #[test]
    fn changed_files_are_merged_after_each_query_across_word_boundaries() {
        use crate::index::{
            bigram_boundary, fuzzy_candidates, literal_candidates, parse_regex_hir,
            regex_candidates,
        };

        let mut lookup = vec![NO_COLUMN; BIGRAM_KEY_SLOTS];
        lookup[key_slot(key(b'a', b'b'))] = 0;
        lookup[key_slot(key(b'c', b'd'))] = 1;
        let words = vec![1, 1, 2, 2, 1, 0];
        let index = BigramFilter::new(lookup.clone(), words.clone(), 2, 3, 130, 130);
        assert!(index.is_ready());
        assert_eq!(index.lookup(), lookup);
        assert_eq!(index.dense_data(), words);
        assert_eq!(index.column(key(31, b'b')), NO_COLUMN);
        assert_eq!(index.column(key(b'a', 127)), NO_COLUMN);
        assert_eq!(index.query(b"AB"), Some(vec![1, 1, 2]));
        assert!(!BigramFilter::is_candidate(&words, 6 * 64));

        let mut changes = BigramOverlay::new(130);
        assert_eq!(changes.query_modified(b"ab").count(), 0);
        changes.delete_file(64);
        changes.delete_file(129);
        changes.modify_file(65, b"cD");
        changes.modify_file(66, b"xy");
        changes.set_modified(127, None);
        changes.modify_file(221, b"ab");
        changes.modify_file(130, b"ab");
        assert!(changes.has_modified(130));
        changes.delete_file(130);
        assert!(!changes.has_modified(130));
        assert_eq!(changes.tombstones(), [0, 1, 2]);
        let overlay = Some(&changes);
        assert_eq!(bigram_boundary(overlay, 222), 130);
        assert_eq!(bigram_boundary(None, 222), 222);

        let index = Some(&index);
        let unknown = 1 << 63;
        let literals = literal_candidates(index, overlay, &["ab", "cd"]).unwrap();
        assert_eq!(literals, [3, unknown | 2, 0]);
        assert!(literal_candidates(index, overlay, &["ab", "x"]).is_none());
        let hir = parse_regex_hir("ab", false).unwrap();
        let expected = Some(vec![1, unknown | 6, 0]);
        assert_eq!(regex_candidates(index, overlay, &hir), expected);
        assert_eq!(fuzzy_candidates(index, overlay, "ab"), expected);
    }

    #[test]
    fn skip_bigrams_filter_across_control_bytes_and_partial_words() {
        let builder = BigramIndexBuilder::new(66);
        let skip = BigramIndexBuilder::new(66);
        let mut expected = vec![0; 2];
        for file_idx in 0..66 {
            let content: &[u8] = if file_idx % 8 == 1 {
                expected[file_idx / 64] |= 1 << (file_idx % 64);
                b"a\nb"
            } else {
                b"xy"
            };
            builder.add_file_content(&skip, file_idx, content);
        }
        let mut index = builder.compress(None);
        index.set_skip_index(skip.compress(Some(SKIP_INDEX_MIN_DENSITY_PCT)));

        assert_eq!(index.query(b"a\nb"), Some(expected));
        assert_eq!(index.query(b"a\nq"), None);
        assert_eq!(index.query(b"a"), None);
    }

    #[test]
    fn every_marker_byte_packs_into_the_expected_bitmap_lane() {
        for bits in 0..=u8::MAX {
            let mut data = Vec::new();
            for i in 0..8 {
                if bits & (1 << i) != 0 {
                    data.extend([b'A', b'p' + i, b'Q', 0, b'p' + i]);
                }
            }
            let (adjacent, skipped) = marked_pairs(&data);
            let expected = u64::from(bits) << 48;
            assert_eq!(adjacent[seen_key(b'a', b'p') / 64], expected);
            assert_eq!(skipped[seen_key(b'q', b'p') / 64], expected);
        }
    }

    #[test]
    fn sparse_column_matches_lean_vector_across_leb128_boundaries() {
        let mut bits = vec![0u64; 260];
        for pos in [0, 63, 64, 192, 16_576] {
            bits[pos / 64] |= 1 << (pos % 64);
        }
        let mut data = Vec::new();
        encode_sparse_column(&bits, &mut data);
        assert_eq!(data, [0, 63, 1, 128, 1, 128, 128, 1]);
        sparse_roundtrip(&bits);
    }

    #[test]
    fn sparse_column_roundtrip_variants() {
        sparse_roundtrip(&[]);
        sparse_roundtrip(&[0]);
        sparse_roundtrip(&[0, 0, 1]);
        sparse_roundtrip(&[1]);
        sparse_roundtrip(&[1 << 63]);
        sparse_roundtrip(&[0, 0, 0, 1 << 5, 0, 0]);
        sparse_roundtrip(&[u64::MAX, u64::MAX]);
        // gaps above 127 exercise multi-byte varints
        let mut wide = vec![0u64; 64];
        wide[0] = 1;
        wide[10] = 1 << 3;
        wide[63] = 1 << 63;
        sparse_roundtrip(&wide);
        let pseudo: Vec<u64> = (0..37u64)
            .map(|i| i.wrapping_mul(0xD1B5_4A32_D192_ED03))
            .collect();
        sparse_roundtrip(&pseudo);
    }

    #[test]
    fn unmappable_slab_degrades_to_no_prefilter() {
        // The slab size overflows on both 32-bit and 64-bit targets.
        let consec = BigramIndexBuilder::new(usize::MAX);
        let skip = BigramIndexBuilder::new(usize::MAX);
        consec.add_file_content(&skip, 0, b"hello world");
        assert!(!consec.is_ready());

        let index = consec.compress(None);
        assert_eq!(index.columns_used(), 0);
        assert!(!index.has_key(key(b'h', b'e')));
        assert_eq!(skip.compress(Some(1)).columns_used(), 0);

        // A sibling mapping can fail after scratch chunks discover their keys.
        let partial = BigramIndexBuilder::new(64);
        assert!(partial.slab().is_some());
        partial.get_or_alloc_column(seen_key(b'h', b'e'));
        let index = partial.compress(None);
        assert!(!index.is_ready());
        assert_eq!(index.query(b"hello"), None);
        assert_eq!(index.columns_used(), 0);
    }

    #[test]
    fn oversized_minimum_density_drops_every_column() {
        let builder = BigramIndexBuilder::new(2);
        let skip = BigramIndexBuilder::new(2);
        builder.add_file_content(&skip, 0, b"ab");
        builder.add_file_content(&skip, 1, b"cd");
        assert_eq!(builder.compress(Some(1 << 31)).columns_used(), 0);
    }

    #[test]
    fn compression_keeps_the_bitset_when_encoded_gaps_tie() {
        let adjacent = BigramIndexBuilder::new(151);
        let skipped = BigramIndexBuilder::new(151);
        // The gap to file 128 takes two bytes. The next 22 take one each, tying three words.
        for i in 0..151 {
            let bytes = if i < 128 { b"\n\n" } else { b"aa" };
            adjacent.add_file_content(&skipped, i, bytes);
        }
        let index = adjacent.compress(None);
        assert_eq!(index.dense_count(), 1);
        assert_eq!(index.sparse_count(), 0);
    }

    #[test]
    fn compression_uses_populated_files_and_exact_storage_boundaries() {
        let adjacent = BigramIndexBuilder::new(129);
        let skipped = BigramIndexBuilder::new(129);
        assert!(!adjacent.is_ready());
        // Both indexes get the same pairs. Only 100 files contribute to density.
        let counts = [5, 6, 11, 12, 23, 24, 89, 90];
        for i in 0..100 {
            let mut content = vec![b'\n'; 2];
            for (byte, count) in (b'a'..).zip(counts) {
                if i < count {
                    content.extend([byte, byte, byte, b'\n', b'\n']);
                }
            }
            adjacent.add_file_content(&skipped, i, &content);
            assert!(adjacent.is_ready());
        }

        let mut index = adjacent.compress(None);
        let skip = skipped.compress(Some(12));
        assert_eq!(index.file_count(), 129);
        assert_eq!(index.populated(), 100);
        assert_eq!(index.words(), 3);
        assert_eq!(index.columns_used(), 7);
        assert_eq!(skip.columns_used(), 4);
        assert_eq!(skip.dense_count(), 2);
        assert_eq!(skip.sparse_count(), 2);
        assert_eq!(skip.sparse_bytes(), 12 + 23 + 3 * size_of::<u32>());
        for (byte, count) in (b'a'..).zip(counts) {
            let pair = key(byte, byte);
            assert_eq!(index.has_key(pair), count < 90);
            assert_eq!(skip.has_key(pair), (12..90).contains(&count));
            let common = index.common_column_bitset(pair);
            assert_eq!(common.is_some(), (6..90).contains(&count));
            if let Some(bits) = common {
                assert_eq!(BigramFilter::count_candidates(&bits), count);
            }
        }

        let overhead = BIGRAM_KEY_SLOTS * 2 + BIGRAM_KEY_SLOTS.div_ceil(64) * 8;
        assert_eq!(skip.heap_bytes(), overhead + 2 * 24 + skip.sparse_bytes());
        let total = index.heap_bytes() + skip.heap_bytes();
        index.set_skip_index(skip);
        assert_eq!(index.heap_bytes(), total);
    }

    #[test]
    fn compress_picks_sparse_for_rare_bigrams_and_queries_agree() {
        // 4096 files: "zq" in 5% of them (sparse), "ab" in 50% (dense)
        let n = 4096;
        let consec = BigramIndexBuilder::new(n);
        let skip = BigramIndexBuilder::new(n);
        for i in 0..n {
            let mut content = String::from("padding text ");
            if i % 20 == 0 {
                content.push_str("zq");
            }
            if i % 2 == 0 {
                content.push_str(" ab");
            }
            consec.add_file_content(&skip, i, content.as_bytes());
        }
        let index = consec.compress(Some(1));
        assert!(index.sparse_count() >= 1, "rare column should be sparse");
        assert!(index.dense_count() >= 1, "common column should stay dense");

        let zq = index.query(b"zq").expect("zq tracked");
        for i in 0..n {
            assert_eq!(BigramFilter::is_candidate(&zq, i), i % 20 == 0, "file {i}");
        }
        let ab = index.query(b"ab").expect("ab tracked");
        for i in 0..n {
            assert_eq!(BigramFilter::is_candidate(&ab, i), i % 2 == 0, "file {i}");
        }
        let both = index.query(b"zq ab").expect("tracked");
        for i in 0..n {
            assert_eq!(
                BigramFilter::is_candidate(&both, i),
                i % 20 == 0,
                "file {i}"
            );
        }
    }

    #[test]
    fn exhausted_column_ids_never_alias_existing_columns() {
        let builder = BigramIndexBuilder::new(64);
        let mut keys = (32..=126).flat_map(|a| (32..=126).map(move |b| u16::from_be_bytes([a, b])));
        for id in 0..MAX_BIGRAM_COLUMNS as u16 {
            assert_eq!(
                builder.get_or_alloc_column(builder_key(keys.next().unwrap())),
                id
            );
        }
        let absent = keys.next().unwrap();
        for _ in 0..=u16::MAX {
            assert_eq!(builder.get_or_alloc_column(builder_key(absent)), NO_COLUMN);
        }
        assert_eq!(builder.columns_used() as usize, MAX_BIGRAM_COLUMNS);
    }

    #[test]
    fn pair_bits_match_query_slots_for_every_byte() {
        for hi in 0..=u8::MAX {
            let (_, row, _) = PAIR_BITS[hi as usize];
            for lo in 0..=u8::MAX {
                let (bit, _, word) = PAIR_BITS[lo as usize];
                if !(32..=126).contains(&hi) || !(32..=126).contains(&lo) {
                    assert!(row == 0 || bit == 0);
                    assert_eq!(normalized_key(hi, lo), None);
                    continue;
                }
                assert_eq!(normalized_key(hi, lo), Some(key(hi, lo)));
                let seen = seen_key(hi.to_ascii_lowercase(), lo.to_ascii_lowercase());
                assert!(seen >> 6 < SEEN_WORDS);
                assert_eq!(usize::from(row | word), seen >> 6);
                assert_eq!(bit, 1 << (seen & 63));
                assert_eq!(seen_key_slot(seen), key_slot(key(hi, lo)));
            }
        }
    }

    fn builder_key(k: u16) -> usize {
        let [hi, lo] = k.to_be_bytes();
        seen_key(hi, lo)
    }

    /// Build a key the same way `add_file_content` does: two printable-ASCII
    /// bytes, lowercased.
    fn key(a: u8, b: u8) -> u16 {
        u16::from_be_bytes([a.to_ascii_lowercase(), b.to_ascii_lowercase()])
    }

    /// Return the sorted list of (consec, skip) bigram keys that should appear
    /// for `content`. Used as the reference implementation.
    fn expected_bigrams(content: &[u8]) -> (Vec<u16>, Vec<u16>) {
        let mut consec: std::collections::BTreeSet<u16> = Default::default();
        let mut skip: std::collections::BTreeSet<u16> = Default::default();
        let printable = |b: u8| (32..=126).contains(&b);
        for i in 1..content.len() {
            let a = content[i - 1];
            let b = content[i];
            if printable(a) && printable(b) {
                consec.insert(key(a, b));
            }
            if i >= 2 {
                let a = content[i - 2];
                let b = content[i];
                if printable(a) && printable(b) {
                    skip.insert(key(a, b));
                }
            }
        }
        (consec.into_iter().collect(), skip.into_iter().collect())
    }

    /// Query: does the builder record file 0 as having this bigram set?
    fn builder_has_key_for_file_0(b: &BigramIndexBuilder, k: u16) -> bool {
        let [first, second] = k.to_be_bytes();
        if !(32..=126).contains(&first) || !(32..=126).contains(&second) {
            return false;
        }
        let col = b.lookup[builder_key(k)].load(Ordering::Relaxed);
        if col == NO_COLUMN {
            return false;
        }
        b.column_bitset(col)[0] & 1 != 0
    }

    fn run_and_compare(content: &[u8]) {
        let consec = BigramIndexBuilder::new(1);
        let skip = BigramIndexBuilder::new(1);
        consec.add_file_content(&skip, 0, content);

        let (expected_consec, expected_skip) = expected_bigrams(content);

        let recorded = |builder| {
            (0..=u16::MAX)
                .filter(|&key| builder_has_key_for_file_0(builder, key))
                .collect::<Vec<_>>()
        };
        assert_eq!(recorded(&consec), expected_consec);
        assert_eq!(recorded(&skip), expected_skip);

        let mut modified = extract_bigrams(content);
        modified.sort_unstable();
        assert_eq!(modified, expected_consec);
    }

    #[test]
    fn add_file_empty_is_noop() {
        let consec = BigramIndexBuilder::new(1);
        let skip = BigramIndexBuilder::new(1);
        consec.add_file_content(&skip, 0, b"");
        assert_eq!(consec.columns_used(), 0);
        assert_eq!(skip.columns_used(), 0);
        // populated counter not incremented for empty input
        assert_eq!(consec.populated.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn add_file_single_byte_is_noop() {
        let consec = BigramIndexBuilder::new(1);
        let skip = BigramIndexBuilder::new(1);
        consec.add_file_content(&skip, 0, b"a");
        assert_eq!(consec.columns_used(), 0);
        assert_eq!(skip.columns_used(), 0);
    }

    #[test]
    fn add_file_two_bytes_consec_only() {
        // With exactly 2 bytes there's no skip bigram (needs i >= 2 in the loop).
        run_and_compare(b"ab");
    }

    #[test]
    fn add_file_three_bytes_has_skip() {
        // "abc" -> consec {"ab", "bc"}, skip {"ac"}
        run_and_compare(b"abc");
    }

    #[test]
    fn add_file_ascii_words() {
        run_and_compare(b"hello world");
        run_and_compare(b"the quick brown fox jumps over the lazy dog");
        run_and_compare(b"fn main() { println!(\"hi\"); }");
    }

    #[test]
    fn add_file_case_is_lowered() {
        // Uppercase should be lowercased before keying, so "AB" == "ab".
        let upper = BigramIndexBuilder::new(1);
        let upper_skip = BigramIndexBuilder::new(1);
        upper.add_file_content(&upper_skip, 0, b"ABC");

        let lower = BigramIndexBuilder::new(1);
        let lower_skip = BigramIndexBuilder::new(1);
        lower.add_file_content(&lower_skip, 0, b"abc");

        // Both should have identical bigram keys.
        for k in 0u32..=0xFFFF {
            let u = builder_has_key_for_file_0(&upper, k as u16);
            let l = builder_has_key_for_file_0(&lower, k as u16);
            assert_eq!(u, l, "consec 0x{k:04x}: upper={u} lower={l}");
            let u = builder_has_key_for_file_0(&upper_skip, k as u16);
            let l = builder_has_key_for_file_0(&lower_skip, k as u16);
            assert_eq!(u, l, "skip 0x{k:04x}: upper={u} lower={l}");
        }
    }

    #[test]
    fn add_file_rejects_non_printable() {
        // Bigrams where either byte is outside 32..=126 are rejected. But
        // the skip-1 bigram can still connect two printable bytes across a
        // non-printable one: for "\0a\0b", consec sees no valid pair but
        // skip sees (a,b) at i=3. Use the reference implementation.
        run_and_compare(b"\0a\0b");

        // All-zero input: truly nothing recorded.
        let consec = BigramIndexBuilder::new(1);
        let skip = BigramIndexBuilder::new(1);
        consec.add_file_content(&skip, 0, b"\0\0\0\0");
        assert_eq!(consec.columns_used(), 0);
        assert_eq!(skip.columns_used(), 0);
    }

    #[test]
    fn add_file_mixed_printable_and_control() {
        // "a\tb\nc d" — \t (9) and \n (10) are below 32. Consec:
        //   (a, \t) x, (\t, b) x, (b, \n) x, (\n, c) x, (c, ' ') ok, (' ', d) ok
        // Skip (i-2, i):
        //   (a, b) ok, (\t, \n) x, (b, c) ok, (\n, ' ') x, (c, d) ok
        run_and_compare(b"a\tb\nc d");
    }

    #[test]
    fn add_file_repeats_are_deduped() {
        let repeated = b"ab".repeat(LONG_CONTENT_MIN_LEN);
        run_and_compare(&repeated[..LONG_CONTENT_MIN_LEN - 1]);
        run_and_compare(&repeated);
    }

    #[test]
    fn overlapping_word_inserts_preserve_every_bit() {
        let index = BigramIndexBuilder::new(64);
        let skip = BigramIndexBuilder::new(64);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (index, skip) = (&index, &skip);
                scope.spawn(move || {
                    for file in (i..64).step_by(8) {
                        index.add_file_content(skip, file, b"abc");
                    }
                });
            }
        });
        for (builder, pair) in [(&index, b'b'), (&skip, b'c')] {
            let col = builder.lookup[seen_key(b'a', pair)].load(Ordering::Relaxed);
            assert_eq!(builder.column_bitset(col), [u64::MAX]);
        }
    }

    #[test]
    fn invalid_file_index_never_updates_either_builder() {
        let index = BigramIndexBuilder::new(65);
        let skip = BigramIndexBuilder::new(64);
        index.add_file_content(&skip, 64, b"abc");
        index.add_file_content(&skip, usize::MAX, b"abc");
        assert!(!index.is_ready());
        assert!(!skip.is_ready());
    }

    #[test]
    fn add_file_tombstone_separation() {
        // Two separate files share no bits; file 1's content doesn't bleed
        // into file 0's row and vice-versa.
        let consec = BigramIndexBuilder::new(2);
        let skip = BigramIndexBuilder::new(2);
        consec.add_file_content(&skip, 0, b"xy");
        consec.add_file_content(&skip, 1, b"zw");

        let key_xy = key(b'x', b'y');
        let key_zw = key(b'z', b'w');

        // file 0 has "xy" but not "zw"
        let col_xy = consec.lookup[builder_key(key_xy)].load(Ordering::Relaxed);
        let col_zw = consec.lookup[builder_key(key_zw)].load(Ordering::Relaxed);
        let bitset_xy = consec.column_bitset(col_xy)[0];
        let bitset_zw = consec.column_bitset(col_zw)[0];
        assert_eq!(bitset_xy & 0b01, 0b01, "file 0 should have xy");
        assert_eq!(bitset_zw & 0b01, 0, "file 0 should NOT have zw");
        assert_eq!(bitset_xy & 0b10, 0, "file 1 should NOT have xy");
        assert_eq!(bitset_zw & 0b10, 0b10, "file 1 should have zw");
    }

    #[test]
    fn add_file_long_content() {
        // Stress test: ~8 KB of printable ASCII. Should complete without
        // overflowing any stack-local bitset and produce the full set.
        let mut buf = Vec::with_capacity(8192);
        for i in 0..8192 {
            buf.push(32u8 + ((i * 7) % 95) as u8); // cycle through printable range
        }
        run_and_compare(&buf);
    }

    #[test]
    fn mixed_bytes_match_reference_across_buffer_boundaries() {
        let bytes: Vec<_> = (0..=BYTE_TABLE_MIN_LEN).map(|i| (i * 31) as u8).collect();
        for len in [
            2,
            3,
            15,
            16,
            17,
            31,
            32,
            33,
            127,
            128,
            LONG_CONTENT_MIN_LEN - 1,
            LONG_CONTENT_MIN_LEN,
            LONG_CONTENT_MIN_LEN + 1,
            1023,
            1024,
            1025,
            BYTE_TABLE_MIN_LEN - 1,
            BYTE_TABLE_MIN_LEN,
            bytes.len(),
        ] {
            run_and_compare(&bytes[..len]);
        }
        let pairs: Vec<_> = (0..=u16::MAX).flat_map(u16::to_be_bytes).collect();
        run_and_compare(&pairs);
        assert_eq!(
            extract_bigrams(b"BaBA\n~ \0!!\xffab"),
            [
                key(b'b', b'a'),
                key(b'a', b'b'),
                key(b'~', b' '),
                key(b'!', b'!')
            ]
        );
    }

    #[test]
    fn add_file_respects_file_count_boundary() {
        // file_count=100, file_idx=63 (last bit in word 0) and file_idx=64
        // (first bit in word 1). Make sure the word_idx math is right.
        let consec = BigramIndexBuilder::new(100);
        let skip = BigramIndexBuilder::new(100);
        consec.add_file_content(&skip, 63, b"ab");
        consec.add_file_content(&skip, 64, b"cd");

        let kab = key(b'a', b'b');
        let kcd = key(b'c', b'd');
        let col_ab = consec.lookup[builder_key(kab)].load(Ordering::Relaxed);
        let col_cd = consec.lookup[builder_key(kcd)].load(Ordering::Relaxed);

        let ab_bitset = consec.column_bitset(col_ab);
        let cd_bitset = consec.column_bitset(col_cd);
        // ab in word 0, bit 63
        assert_eq!(ab_bitset[0], 1u64 << 63);
        assert_eq!(ab_bitset[1], 0);
        // cd in word 1, bit 0
        assert_eq!(cd_bitset[0], 0);
        assert_eq!(cd_bitset[1], 1);
    }

    #[test]
    fn binary_check_skips_cancelled_and_deferred_reads() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("data"), b"x\0x").unwrap();
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let mut file = FileItem::new_raw(0, 3, 0, None, false);
        file.set_path(store.add_file_immediate("data", 0));
        let mut scan = ScanFile::capture(&[file]);
        for (cancelled, deferred, expected) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            scan[0].needs_stat = deferred;
            sniff_binary_for_non_indexable(
                &mut scan,
                tmp.path(),
                store.as_arena_ptr(),
                false,
                &std::sync::atomic::AtomicBool::new(cancelled),
            );
            assert_eq!(scan[0].detected_binary, expected);
        }
    }

    #[test]
    fn a_skipped_file_does_not_drop_the_rest_of_its_chunk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();

        // Cross chunk boundaries with empty, binary, single-byte, and text files.
        let mut names: Vec<String> = vec!["a_empty.txt".to_string()];
        std::fs::write(base.join("a_empty.txt"), "").unwrap();
        let long_content = "Alpha z9?! \t énding and more content\n".repeat(64);
        let all_pairs: String = (' '..='~')
            .flat_map(|a| (' '..='~').flat_map(move |b| [a, b]))
            .collect();
        for i in 0..BIGRAM_CHUNK_FILES * 2 + 17 {
            let name = format!("f{i}.txt");
            let body = if i == 8 {
                &all_pairs
            } else if i == BIGRAM_CHUNK_FILES {
                "unicorn\0binary\n"
            } else if i == BIGRAM_CHUNK_FILES * 2 {
                "x"
            } else if i == BIGRAM_CHUNK_FILES / 2 {
                "zq xv? unique to the first chunk"
            } else if i % 17 == 3 {
                &long_content
            } else if i % 9 < 2 {
                "the unicorn line\n"
            } else {
                "plain filler content\n"
            };
            std::fs::write(base.join(&name), body).unwrap();
            names.push(name);
        }

        let mut files: Vec<FileItem> = names
            .iter()
            .map(|name| {
                let size = std::fs::metadata(base.join(name)).unwrap().len();
                FileItem::new_raw(0, size, 0, None, false)
            })
            .collect();
        let (store, strings) =
            crate::simd_path::build_chunked_path_store_from_strings(&names, &files);
        for (file, path) in files.iter_mut().zip(strings) {
            file.set_path(path);
        }

        // These disappear between the directory scan and the index read.
        let missing = [67, BIGRAM_CHUNK_FILES + 71];
        for i in missing {
            std::fs::remove_file(base.join(&names[i])).unwrap();
        }
        let index = build_bigram_index(
            &mut ScanFile::capture(&files),
            base,
            store.as_arena_ptr(),
            &crate::parallelism::BACKGROUND_THREAD_POOL,
            false,
        );
        let reference = BigramIndexBuilder::new(files.len());
        let reference_skip = BigramIndexBuilder::new(files.len());
        for (file_idx, name) in names.iter().enumerate() {
            if missing.contains(&file_idx) {
                continue;
            }
            let content = std::fs::read(base.join(name)).unwrap();
            if !content.contains(&0) {
                reference.add_file_content(&reference_skip, file_idx, &content);
            }
        }
        let mut reference = reference.compress(/*min_density_pct*/ None);
        reference.set_skip_index(reference_skip.compress(Some(SKIP_INDEX_MIN_DENSITY_PCT)));
        assert_eq!(index.populated(), reference.populated());

        for hi in 32u8..=126 {
            for lo in 32u8..=126 {
                let key = key(hi, lo);
                assert_eq!(
                    (
                        index.column_bitset(key),
                        index.skip_index.as_ref().unwrap().column_bitset(key),
                    ),
                    (
                        reference.column_bitset(key),
                        reference.skip_index.as_ref().unwrap().column_bitset(key),
                    ),
                    "parallel build differs for bigram {key:#06x}",
                );
            }
        }
        let candidates = index
            .query(b"unicorn")
            .expect("the text files must be in the index");

        assert!(
            BigramFilter::is_candidate(&candidates, 1),
            "f0.txt is behind the skipped file and must still be a candidate"
        );
        assert!(BigramFilter::is_candidate(&candidates, 2));
        assert_eq!(index.incomplete.len(), missing.len());
        for i in missing {
            assert!(index.incomplete.contains(&(i, files[i].size)));
            assert!(BigramFilter::is_candidate(&candidates, i));
        }
        assert_eq!(
            index.heap_bytes(),
            reference.heap_bytes() + std::mem::size_of_val(index.incomplete.as_ref())
        );
        // Files without the needle stay filtered out.
        assert!(!BigramFilter::is_candidate(&candidates, 5));
    }
}
