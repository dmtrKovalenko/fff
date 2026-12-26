use ahash::AHashMap;
use memmap2::Mmap;
use std::ops::Range;
use std::sync::Arc;

const SIMD_CHUNK_BYTES: usize = 16;

/// Read-only directory chunks and path records in the owning store.
#[derive(Clone, Copy)]
pub struct ArenaPtr {
    chunks: *const u8,
    indices: *const u32,
}

// SAFETY: The arena is a read-only immutable part of file sync
unsafe impl Send for ArenaPtr {}
unsafe impl Sync for ArenaPtr {}

impl ArenaPtr {
    #[inline]
    pub fn new(chunks: *const u8, indices: *const u32) -> Self {
        Self { chunks, indices }
    }

    #[inline]
    pub fn null() -> Self {
        Self {
            chunks: std::ptr::null(),
            indices: std::ptr::null(),
        }
    }

    #[inline]
    pub fn as_ptr(self) -> *const u8 {
        self.chunks
    }

    #[inline]
    fn chunk_ptr(self, idx: u32) -> *const u8 {
        unsafe { self.chunks.add(idx as usize * SIMD_CHUNK_BYTES) }
    }
}

impl std::fmt::Debug for ArenaPtr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "--arena-raw-pointer-0x({:?})", self.chunks)
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, rkyv::Archive, rkyv::Serialize)]
#[rkyv(attr(repr(align(16))))]
pub(crate) struct SimdChunk(pub(crate) [u8; SIMD_CHUNK_BYTES]);

impl Default for SimdChunk {
    #[inline]
    fn default() -> Self {
        Self([0u8; SIMD_CHUNK_BYTES])
    }
}

impl std::fmt::Debug for SimdChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Show the actual bytes, trimming trailing zeros for readability
        let end = self.0.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        write!(f, "SimdChunk({:?})", &self.0[..end])
    }
}

pub use crate::constants::PATH_BUF_SIZE;

// Directories (filename_offset == byte_len) contain chunk IDs.
// File records contain an arena-local directory offset followed by a packed name.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ChunkedString {
    index_offset: u32,
    pub byte_len: u16,
    /// Byte offset where the filename begins. 0 for root-level files.
    pub filename_offset: u16,
}

impl ChunkedString {
    pub fn empty() -> Self {
        Self {
            index_offset: 0,
            byte_len: 0,
            filename_offset: 0,
        }
    }

    #[inline]
    pub fn new(index_offset: u32, byte_len: u16, filename_offset: u16) -> Self {
        Self {
            index_offset,
            byte_len,
            filename_offset,
        }
    }

    #[inline]
    pub fn index_offset(&self) -> u32 {
        self.index_offset
    }

    #[inline]
    fn name_len(&self) -> usize {
        self.byte_len.saturating_sub(self.filename_offset) as usize
    }

    #[inline]
    fn directory(&self, arena: ArenaPtr) -> &[u32] {
        let count = usize::from(self.filename_offset.min(self.byte_len)).div_ceil(SIMD_CHUNK_BYTES);
        if count == 0 {
            return &[];
        }
        // Files start with the arena-local directory offset. Layer imports can remap parent IDs.
        unsafe {
            let mut start = arena.indices.add(self.index_offset as usize);
            if self.name_len() != 0 {
                start = arena.indices.add(*start as usize);
            }
            core::slice::from_raw_parts(start, count)
        }
    }

    #[inline]
    pub(crate) fn filename_str(&self, arena: ArenaPtr) -> &str {
        let len = self.name_len();
        if len == 0 {
            return "";
        }
        // Builders and checked snapshot loads guarantee a complete UTF-8 name at this offset.
        unsafe {
            let word = arena.indices.add(self.index_offset as usize + 1);
            let ptr = word.sub(back_distance(*word)).cast();
            std::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr, len))
        }
    }

    pub(crate) fn stored_words(&self, words: &[u32]) -> usize {
        let len = self.name_len();
        if len == 0 {
            usize::from(self.byte_len).div_ceil(SIMD_CHUNK_BYTES)
        } else if back_distance(words[self.index_offset as usize + 1]) != 0 {
            2
        } else {
            1 + len.div_ceil(4)
        }
    }

    fn checked_name_bytes<'a>(&self, words: &'a [u32]) -> Option<(u32, &'a [u8])> {
        let len = usize::from(self.byte_len.checked_sub(self.filename_offset)?);
        let start = self.index_offset as usize;
        let parent = *words.get(start)?;
        let word = start.checked_add(1)?;
        let distance = back_distance(*words.get(word)?);
        if distance != 0 && distance <= len.div_ceil(4) {
            return None;
        }
        let offset = word.checked_sub(distance)?;
        Some((parent, word_bytes(words.get(offset..)?).get(..len)?))
    }

    pub(crate) fn checked_filename<'a>(&self, words: &'a [u32], dir: &Self) -> Option<&'a str> {
        let (parent, name) = self.checked_name_bytes(words)?;
        if self.filename_offset != dir.byte_len || parent != dir.index_offset {
            return None;
        }
        std::str::from_utf8(name).ok()
    }

    pub(crate) fn checked_str<'a>(
        &self,
        chunks: &[SimdChunk],
        words: &[u32],
        buf: &'a mut [u8],
    ) -> Option<&'a str> {
        let text = buf.get_mut(..self.byte_len as usize)?;
        let (dir, name) = text.split_at_mut_checked(self.filename_offset as usize)?;
        let parent = if name.is_empty() {
            self.index_offset
        } else {
            let (parent, bytes) = self.checked_name_bytes(words)?;
            name.copy_from_slice(bytes);
            parent
        };
        read_chunks(dir, chunks, words.get(parent as usize..)?)?;
        let text = std::str::from_utf8(text).ok()?;
        text.is_char_boundary(self.filename_offset as usize)
            .then_some(text)
    }

    #[inline]
    pub(crate) fn equals(&self, arena: ArenaPtr, other: &str) -> bool {
        if other.len() != self.byte_len as usize {
            return false;
        }
        let (dir, name) = other.as_bytes().split_at(other.len() - self.name_len());
        name == self.filename_str(arena).as_bytes()
            && self
                .directory(arena)
                .iter()
                .zip(dir.chunks(SIMD_CHUNK_BYTES))
                .all(|(&index, expected)| {
                    let actual = unsafe {
                        core::slice::from_raw_parts(arena.chunk_ptr(index), expected.len())
                    };
                    actual == expected
                })
    }

    #[inline]
    pub(crate) fn common_suffix_len_ignore_ascii_case(
        &self,
        arena: ArenaPtr,
        other: &[u8],
    ) -> usize {
        let name = self.filename_str(arena).as_bytes();
        let mut matched = matching_suffix(name, other);
        if matched < name.len() || matched == other.len() {
            return matched;
        }
        let mut remaining = self.byte_len as usize - name.len();
        for &chunk in self.directory(arena).iter().rev() {
            let len = (remaining - 1) % SIMD_CHUNK_BYTES + 1;
            let bytes = unsafe { core::slice::from_raw_parts(arena.chunk_ptr(chunk), len) };
            let count = matching_suffix(bytes, &other[..other.len() - matched]);
            matched += count;
            if count < len || matched == other.len() {
                break;
            }
            remaining -= len;
        }
        matched
    }

    #[inline]
    pub(crate) fn has_extension(&self, arena: ArenaPtr, extension: &str) -> bool {
        if self.name_len() <= extension.len() + 1 {
            return false;
        }
        let name = self.filename_str(arena).as_bytes();
        let dot = name.len() - extension.len() - 1;
        name[dot] == b'.' && name[dot + 1..].eq_ignore_ascii_case(extension.as_bytes())
    }

    #[inline]
    pub fn read_to_buf<'a>(&self, arena: ArenaPtr, buf: &'a mut [u8]) -> &'a str {
        let total = self.byte_len as usize;
        let indices = self.directory(arena);
        let name = self.filename_str(arena);
        let dir = total - name.len();
        if buf.len() < total.max(indices.len() * SIMD_CHUNK_BYTES) {
            return copy_truncated(buf, arena, indices, dir, name);
        }
        // The destination covers the final padded chunk. Both parts are valid UTF-8.
        unsafe {
            copy_parts(buf.as_mut_ptr(), arena, indices, dir, name);
            std::str::from_utf8_unchecked(&buf[..total])
        }
    }

    #[inline]
    pub fn write_dir_to(&self, arena: ArenaPtr, out: &mut String) {
        out.clear();
        self.append_parts(arena, "", out);
    }

    #[inline]
    pub fn write_filename_to(&self, arena: ArenaPtr, out: &mut String) {
        out.clear();
        out.push_str(self.filename_str(arena));
    }

    #[inline]
    pub fn write_to_string(&self, arena: ArenaPtr, out: &mut String) {
        out.clear();
        self.append_to_string(arena, out);
    }

    #[inline]
    pub(crate) fn append_to_string(&self, arena: ArenaPtr, out: &mut String) {
        self.append_parts(arena, self.filename_str(arena), out);
    }

    #[inline]
    fn append_parts(&self, arena: ArenaPtr, name: &str, out: &mut String) {
        let indices = self.directory(arena);
        let dir = self.byte_len as usize - self.name_len();
        let total = dir + name.len();
        out.reserve(total.max(indices.len() * SIMD_CHUNK_BYTES));
        // Capacity covers whole chunks. The filename overwrites any directory padding.
        // Only the initialized UTF-8 path becomes visible.
        unsafe {
            let bytes = out.as_mut_vec();
            let dst = bytes.as_mut_ptr().add(bytes.len());
            copy_parts(dst, arena, indices, dir, name);
            bytes.set_len(bytes.len() + total);
        }
    }
}

impl std::fmt::Debug for ChunkedString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkedString")
            .field("index_offset", &self.index_offset)
            .field("byte_len", &self.byte_len)
            .field("filename_offset", &self.filename_offset)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ChunkedPathStore {
    Owned {
        arena: Vec<SimdChunk>,
        indices: Vec<u32>,
    },
    Mapped {
        map: Arc<Mmap>,
        chunks: Range<usize>,
        words: Range<usize>,
    },
}

impl ChunkedPathStore {
    pub fn from_parts(arena: Vec<SimdChunk>, indices: Vec<u32>) -> Self {
        Self::Owned { arena, indices }
    }

    pub fn chunks(&self) -> &[SimdChunk] {
        match self {
            Self::Owned { arena, .. } => arena,
            // SAFETY: SimdChunk accepts all bit patterns. rkyv validates 16-byte alignment.
            Self::Mapped { map, chunks, .. } => unsafe {
                map[chunks.clone()].align_to::<SimdChunk>().1
            },
        }
    }

    pub fn indices(&self) -> &[u32] {
        match self {
            Self::Owned { indices, .. } => indices,
            // SAFETY: all u32 bit patterns are valid. rkyv validates index alignment.
            Self::Mapped { map, words, .. } => unsafe { map[words.clone()].align_to::<u32>().1 },
        }
    }

    pub fn arena_bytes(&self) -> usize {
        std::mem::size_of_val(self.chunks()) + std::mem::size_of_val(self.indices())
    }

    #[cfg(test)]
    fn unique_chunks(&self) -> usize {
        self.chunks().len()
    }

    #[inline]
    pub fn as_arena_ptr(&self) -> ArenaPtr {
        ArenaPtr::new(self.chunks().as_ptr().cast(), self.indices().as_ptr())
    }
}

const NAME_CACHE_SLOTS: usize = 16_384;
// Stable eviction order keeps repeated snapshot writes deterministic.
const NAME_HASH: ahash::RandomState = ahash::RandomState::with_seeds(0, 0, 0, 0);

#[derive(Clone, Debug)]
pub(crate) struct ChunkedPathStoreBuilder {
    arena: Vec<SimdChunk>,
    indices: Vec<u32>,
    names: Vec<(u32, u16)>,
    chunk_dedup: AHashMap<[u8; SIMD_CHUNK_BYTES], u32>,
}

impl ChunkedPathStoreBuilder {
    pub fn new(estimated_files: usize) -> Self {
        Self::with_capacity(estimated_files, estimated_files / 4)
    }

    pub(crate) fn with_capacity(files: usize, dirs: usize) -> Self {
        // Most directories contribute one new chunk. Six words cover a parent and a 20-byte name.
        let chunks = dirs + dirs / 4;
        Self {
            arena: Vec::with_capacity(chunks),
            indices: Vec::with_capacity((files + dirs) * 6),
            names: vec![(0, 0); files.min(NAME_CACHE_SLOTS).next_power_of_two()],
            chunk_dedup: AHashMap::with_capacity(chunks),
        }
    }

    pub(crate) fn parts(&self) -> (&[SimdChunk], &[u32]) {
        (&self.arena, &self.indices)
    }

    pub fn finish(self) -> ChunkedPathStore {
        let Self {
            mut arena,
            mut indices,
            ..
        } = self;
        arena.shrink_to_fit();
        indices.shrink_to_fit();
        ChunkedPathStore::from_parts(arena, indices)
    }

    pub fn as_arena_ptr(&self) -> ArenaPtr {
        ArenaPtr::new(self.arena.as_ptr() as *const u8, self.indices.as_ptr())
    }

    /// Chunks + index table, like [`ChunkedPathStore::arena_bytes`]; the dedup
    /// table is transient and dropped by `finish`.
    pub fn heap_bytes(&self) -> usize {
        self.arena.len() * SIMD_CHUNK_BYTES + self.indices.len() * std::mem::size_of::<u32>()
    }

    pub fn add_dir_immediate(&mut self, path: &str) -> ChunkedString {
        let len = u16::try_from(path.len()).expect("directory too long");
        let start = self.next_word();
        self.add_chunks(path.as_bytes());
        ChunkedString::new(start, len, len)
    }

    pub fn add_file_immediate(&mut self, path: &str, filename_offset: u16) -> ChunkedString {
        let parent = self.add_dir_immediate(&path[..filename_offset as usize]);
        self.add_file_with_parent(path, &parent)
    }

    pub(crate) fn add_file_with_parent(
        &mut self,
        path: &str,
        parent: &ChunkedString,
    ) -> ChunkedString {
        let (dir, name) = path.split_at(parent.byte_len as usize);
        debug_assert!(parent.equals(self.as_arena_ptr(), dir));
        if name.is_empty() {
            return parent.clone();
        }
        let len = u16::try_from(path.len()).expect("file path too long");
        let start = self.add_file_name(parent.index_offset, name);
        ChunkedString::new(start, len, parent.byte_len)
    }

    pub(crate) fn add_file_name(&mut self, parent: u32, name: &str) -> u32 {
        let start = self.next_word();
        self.indices.push(parent);
        self.add_name(name);
        start
    }

    fn next_word(&self) -> u32 {
        u32::try_from(self.indices.len()).expect("path arena exceeds u32 word offsets")
    }

    fn add_name(&mut self, name: &str) {
        let start = self.next_word();
        if name.len() > 4 {
            let slot = NAME_HASH.hash_one(name.as_bytes()) as usize & (self.names.len() - 1);
            let (prev, len) = self.names[slot];
            let distance = start - prev;
            if name.len() == len as usize
                && distance <= u32::MAX >> 8
                && &word_bytes(&self.indices[prev as usize..])[..name.len()] == name.as_bytes()
            {
                self.indices.push(((distance << 8) | 0xff).to_le());
                return;
            }
            self.names[slot] = (start, name.len() as u16);
        }
        let (words, tail) = name.as_bytes().as_chunks::<4>();
        self.indices
            .extend(words.iter().copied().map(u32::from_ne_bytes));
        if !tail.is_empty() {
            let mut word = [0; 4];
            word[..tail.len()].copy_from_slice(tail);
            self.indices.push(u32::from_ne_bytes(word));
        }
    }

    fn add_chunks(&mut self, path_bytes: &[u8]) {
        for chunk in path_bytes.chunks(SIMD_CHUNK_BYTES) {
            let mut chunk_bytes = [0u8; SIMD_CHUNK_BYTES];
            chunk_bytes[..chunk.len()].copy_from_slice(chunk);

            let arena_idx = match self.chunk_dedup.get(&chunk_bytes) {
                Some(&idx) => idx,
                None => {
                    let idx = u32::try_from(self.arena.len()).expect("too many directory chunks");
                    self.arena.push(SimdChunk(chunk_bytes));
                    self.chunk_dedup.insert(chunk_bytes, idx);
                    idx
                }
            };

            self.indices.push(arena_idx);
        }
    }
}

// dst must have space for the full directory chunks and for the unpadded path.
#[inline]
unsafe fn copy_parts(dst: *mut u8, arena: ArenaPtr, indices: &[u32], dir: usize, name: &str) {
    unsafe {
        for (i, &id) in indices.iter().enumerate() {
            std::ptr::copy_nonoverlapping(
                arena.chunk_ptr(id),
                dst.add(i * SIMD_CHUNK_BYTES),
                SIMD_CHUNK_BYTES,
            );
        }
        // Copy both ends of common filename lengths without a variable-size memcpy.
        // The two writes may overlap each other, but never the source.
        let dst = dst.add(dir);
        let src = name.as_ptr();
        let n = name.len();
        if (8..16).contains(&n) {
            std::ptr::copy_nonoverlapping(src, dst, 8);
            std::ptr::copy_nonoverlapping(src.add(n - 8), dst.add(n - 8), 8);
        } else if (16..=32).contains(&n) {
            std::ptr::copy_nonoverlapping(src, dst, 16);
            std::ptr::copy_nonoverlapping(src.add(n - 16), dst.add(n - 16), 16);
        } else {
            std::ptr::copy_nonoverlapping(src, dst, n);
        }
    }
}

#[cold]
fn copy_truncated<'a>(
    buf: &'a mut [u8],
    arena: ArenaPtr,
    indices: &[u32],
    dir: usize,
    name: &str,
) -> &'a str {
    let len = buf.len().min(dir + name.len());
    let (prefix, suffix) = buf[..len].split_at_mut(dir.min(len));
    for (out, &idx) in prefix.chunks_mut(SIMD_CHUNK_BYTES).zip(indices) {
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(arena.chunk_ptr(idx), out.len()) });
    }
    suffix.copy_from_slice(&name.as_bytes()[..suffix.len()]);
    let end = std::str::from_utf8(&buf[..len]).map_or_else(|err| err.valid_up_to(), str::len);
    unsafe { std::str::from_utf8_unchecked(&buf[..end]) }
}

// UTF-8 cannot start with 0xff. The other three bytes point back to an inline name.
#[inline]
fn back_distance(word: u32) -> usize {
    let word = u32::from_le(word);
    if word as u8 == 0xff {
        (word >> 8) as usize
    } else {
        0
    }
}

fn word_bytes(words: &[u32]) -> &[u8] {
    // u32 has no padding.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}

fn matching_suffix(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
        .count()
}

fn read_chunks(dst: &mut [u8], chunks: &[SimdChunk], words: &[u32]) -> Option<()> {
    let ids = words.get(..dst.len().div_ceil(SIMD_CHUNK_BYTES))?;
    for (out, &id) in dst.chunks_mut(SIMD_CHUNK_BYTES).zip(ids) {
        out.copy_from_slice(&chunks.get(id as usize)?.0[..out.len()]);
    }
    Some(())
}

#[cfg(test)]
pub(crate) fn build_chunked_path_store_from_strings(
    rel_paths: &[String],
    files: &[crate::types::FileItem],
) -> (ChunkedPathStore, Vec<ChunkedString>) {
    assert_eq!(rel_paths.len(), files.len());
    let mut builder = ChunkedPathStoreBuilder::new(rel_paths.len());
    let strings: Vec<ChunkedString> = rel_paths
        .iter()
        .zip(files.iter())
        .map(|(rel_path, file)| builder.add_file_immediate(rel_path, file.path.filename_offset))
        .collect();
    (builder.finish(), strings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_suffix_matches_contiguous_bytes() {
        let paths = [
            "",
            "src/main.rs",
            "src/components/Controller.tsx",
            "src/日本語/éController.tsx",
            "abcdefghijklmnopABCDEFGHIJKLMNOP.rs",
        ];
        let (store, strings, _) = build_test_store(&paths);
        for (path, chunked) in paths.iter().zip(&strings) {
            for candidate in paths {
                for start in 0..=candidate.len() {
                    let suffix = &candidate.as_bytes()[start..];
                    let expected = path
                        .as_bytes()
                        .iter()
                        .rev()
                        .zip(suffix.iter().rev())
                        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
                        .count();
                    assert_eq!(
                        chunked.common_suffix_len_ignore_ascii_case(store.as_arena_ptr(), suffix),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn short_path_buffers_stop_at_a_character_boundary() {
        let text = "0123456789abcde日本語/é🦀.rs";
        let (store, paths, _) = build_test_store(&[text]);
        let mut buf = [0; 64];
        for len in 0..=buf.len() {
            let end = text.floor_char_boundary(len.min(text.len()));
            assert_eq!(
                paths[0].read_to_buf(store.as_arena_ptr(), &mut buf[..len]),
                &text[..end]
            );
        }
    }

    #[test]
    fn name_cache_collisions_and_growth_preserve_each_filename() {
        let mut builder = ChunkedPathStoreBuilder::new(1);
        let paths = ["a/first.rs", "b/other.rs", "c/first.rs", "d/first.rs"];
        let records = paths.map(|p| builder.add_file_immediate(p, 2));
        let store = builder.finish();
        let arena = store.as_arena_ptr();
        for (record, expected) in records.iter().zip(paths) {
            assert!(record.equals(arena, expected));
        }
        assert_eq!(
            records[2].filename_str(arena).as_ptr(),
            records[3].filename_str(arena).as_ptr()
        );
    }

    #[test]
    fn checked_names_reject_invalid_references_and_mismatched_parents() {
        let mut builder = ChunkedPathStoreBuilder::new(2);
        let first = builder.add_dir_immediate("a/");
        let second = builder.add_dir_immediate("b/");
        builder.add_file_with_parent("a/éfile.rs", &first);
        let path = builder.add_file_with_parent("b/éfile.rs", &second);
        let mut words = builder.indices;
        assert_eq!(path.checked_filename(&words, &second), Some("éfile.rs"));
        assert_eq!(path.checked_filename(&words, &first), None);
        let word = path.index_offset() as usize + 1;
        for distance in [0, 1, 3, word as u32 + 1] {
            words[word] = ((distance << 8) | 0xff).to_le();
            assert!(path.checked_filename(&words, &second).is_none());
        }
        assert!(path.checked_filename(&words[..word], &second).is_none());
    }

    fn make_file_item(path: &str) -> crate::types::FileItem {
        let filename_start = path
            .rfind(std::path::is_separator)
            .map(|i| i + 1)
            .unwrap_or(0) as u16;
        crate::types::FileItem::new_raw(filename_start, 0, 0, None, false)
    }

    fn build_test_store(
        paths: &[&str],
    ) -> (
        ChunkedPathStore,
        Vec<ChunkedString>,
        Vec<crate::types::FileItem>,
    ) {
        let mut files: Vec<crate::types::FileItem> =
            paths.iter().map(|p| make_file_item(p)).collect();
        let path_strings: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
        let (store, strings) = build_chunked_path_store_from_strings(&path_strings, &files);
        for (i, file) in files.iter_mut().enumerate() {
            file.set_path(strings[i].clone());
        }
        (store, strings, files)
    }

    #[test]
    fn file_paths_share_the_entire_parent() {
        let mut expected = ChunkedPathStoreBuilder::new(0);
        let mut actual = ChunkedPathStoreBuilder::new(0);
        let mut paths = Vec::new();
        for length in 0..=64 {
            for suffix in ["", "é/", "日本語/🦀/"] {
                let parent = if length == 0 {
                    suffix.to_string()
                } else {
                    format!("{}/{suffix}", "d".repeat(length))
                };
                expected.add_dir_immediate(&parent);
                let directory = actual.add_dir_immediate(&parent);
                for filename in ["file.rs", "filename_beyond_one_chunk.txt", "é🦀.rs"] {
                    let path = format!("{parent}{filename}");
                    let expected_string = expected.add_file_immediate(&path, parent.len() as u16);
                    let actual_string = actual.add_file_with_parent(&path, &directory);
                    assert!(expected_string.equals(expected.as_arena_ptr(), &path));
                    paths.push((path, actual_string));
                }
            }
        }
        let expected = expected.finish();
        let actual = actual.finish();
        assert!(actual.arena_bytes() < expected.arena_bytes());
        assert_eq!(
            actual
                .chunks()
                .iter()
                .map(|chunk| chunk.0)
                .collect::<Vec<_>>(),
            expected
                .chunks()
                .iter()
                .map(|chunk| chunk.0)
                .collect::<Vec<_>>(),
        );
        let mut buffer = [0; PATH_BUF_SIZE];
        for (path, string) in paths {
            assert_eq!(string.read_to_buf(actual.as_arena_ptr(), &mut buffer), path);
        }
    }

    #[test]
    fn test_chunked_store_empty() {
        let (store, strings, _files) = build_test_store(&[]);
        assert_eq!(strings.len(), 0);
        assert_eq!(store.unique_chunks(), 0);
    }

    #[test]
    fn chunked_extensions_match_contiguous_filenames() {
        let paths = [
            "",
            ".rs",
            "a.",
            "src/long_directory/main.RS",
            "src/é.日本語",
            "dir.rs/file",
            "abcdefghijklmn.rs",
            "abcdefghijklmno.rs",
            "abcdefghijklmnop.rs",
            "a.tar.gz",
        ];
        let (store, strings, _) = build_test_store(&paths);
        for (path, chunked) in paths.iter().zip(&strings) {
            let filename = path.rsplit('/').next().unwrap();
            for extension in [
                "",
                "rs",
                "RS",
                "gz",
                "tar.gz",
                "日本語",
                "語",
                "a/more.than.a.chunk",
            ] {
                assert_eq!(
                    chunked.has_extension(store.as_arena_ptr(), extension),
                    crate::index::constraints::file_has_extension(filename, extension),
                    "{path}, {extension}"
                );
            }
        }
    }

    #[test]
    fn test_chunked_store_basic() {
        let (store, strings, _files) =
            build_test_store(&["src/lib.rs", "src/main.rs", "Cargo.toml"]);
        let arena = store.as_arena_ptr();

        assert_eq!(strings.len(), 3);
        assert_eq!(store.unique_chunks(), 1);

        let mut buf = [0u8; 512];
        assert_eq!(
            strings[0].read_to_buf(arena, &mut buf).len(),
            "src/lib.rs".len()
        );
        assert_eq!(
            strings[2].read_to_buf(arena, &mut buf).len(),
            "Cargo.toml".len()
        );
    }

    #[test]
    fn test_chunked_string_full_path() {
        let (store, strings, _files) = build_test_store(&[
            "src/components/Button.tsx",
            "src/components/Button.test.tsx",
        ]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        let mut buf = [0u8; 512];
        assert_eq!(cs.read_to_buf(arena, &mut buf), "src/components/Button.tsx");
        assert_eq!(cs.byte_len, 25);
        assert_eq!(cs.filename_offset, 15);

        let cs = &strings[1];
        let mut buf = [0u8; 512];
        assert_eq!(
            cs.read_to_buf(arena, &mut buf),
            "src/components/Button.test.tsx"
        );
        assert_eq!(cs.byte_len, 30);
        assert_eq!(cs.filename_offset, 15);
    }

    #[test]
    fn test_chunked_string_dir_and_filename() {
        let (store, strings, _files) = build_test_store(&["src/components/Button.tsx"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        let mut s = String::new();
        cs.write_dir_to(arena, &mut s);
        assert_eq!(s, "src/components/");
        cs.write_filename_to(arena, &mut s);
        assert_eq!(s, "Button.tsx");
    }

    #[test]
    fn test_chunked_string_root_file() {
        let (store, strings, _files) = build_test_store(&["Cargo.toml"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        let mut s = String::new();
        cs.write_dir_to(arena, &mut s);
        assert_eq!(s, "");
        cs.write_filename_to(arena, &mut s);
        assert_eq!(s, "Cargo.toml");
        let mut buf = [0u8; 512];
        assert_eq!(cs.read_to_buf(arena, &mut buf), "Cargo.toml");
    }

    #[test]
    fn test_relative_path_eq_path_exceeding_512_bytes() {
        let mut path = String::new();
        while path.len() < 600 {
            path.push_str("deeply_nested_directory_segment/");
        }
        path.push_str("needle_file.rs");
        assert!(path.len() > 512 && path.len() < PATH_BUF_SIZE);

        let (store, _strings, files) = build_test_store(&[path.as_str(), "src/lib.rs"]);
        let arena = store.as_arena_ptr();

        assert!(
            files[0].relative_path_eq(arena, &path),
            "a PATH_MAX-legal path must compare equal to itself"
        );

        // Short paths keep comparing exactly as before.
        assert!(files[1].relative_path_eq(arena, "src/lib.rs"));
        assert!(!files[1].relative_path_eq(arena, "src/main.rs"));
        assert!(!files[0].relative_path_eq(arena, &path[..path.len() - 1]));
    }

    #[test]
    fn test_filename_str_mid_chunk() {
        let (store, strings, _files) = build_test_store(&["src/components/Button.tsx"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        assert_eq!(cs.filename_offset, 15);
        assert_eq!(cs.byte_len, 25);

        let fname = cs.filename_str(arena);
        assert_eq!(fname, "Button.tsx");
    }

    #[test]
    fn test_filename_str_chunk_aligned() {
        let path = "0123456789abcdef/file.txt";
        let (store, strings, _files) = build_test_store(&[path]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        assert_eq!(cs.filename_offset, 17);

        let fname = cs.filename_str(arena);
        assert_eq!(fname, "file.txt");
    }

    #[test]
    fn test_filename_str_root_file() {
        let (store, strings, _files) = build_test_store(&["Cargo.toml"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        assert_eq!(cs.filename_offset, 0);

        let fname = cs.filename_str(arena);
        assert_eq!(fname, "Cargo.toml");
    }

    #[test]
    fn chunked_equals_matches_string_equality() {
        for len in 0..=100 {
            let path = format!("{}é🦀", "x".repeat(len));
            let (store, strings, _) = build_test_store(&[&path, "src/lib.rs"]);
            let arena = store.as_arena_ptr();
            let mut exact = vec![0; path.len()];
            assert_eq!(strings[0].read_to_buf(arena, &mut exact), path);
            let mut out = String::new();
            strings[0].append_to_string(arena, &mut out);
            assert_eq!(out, path);
            for other in [&path, "", "src/lib.rs", &format!("y{}é🦀", "x".repeat(len))] {
                assert_eq!(strings[0].equals(arena, other), path == other);
            }
            for index in 0..len {
                let mut other = path.clone().into_bytes();
                other[index] = b'y';
                assert!(!strings[0].equals(arena, &String::from_utf8(other).unwrap()));
            }
        }
        assert!(ChunkedString::empty().equals(ArenaPtr::null(), ""));
        assert!(!ChunkedString::empty().equals(ArenaPtr::null(), "x"));
    }

    #[test]
    fn append_paths_preserves_existing_text() {
        let paths = [
            "",
            "src/lib.rs",
            "目录/é🦀.rs",
            "long/path/with/many/components/file.rs",
        ];
        let (store, strings, _) = build_test_store(&paths);
        let mut output = String::from("prefix:");
        for string in &strings {
            string.append_to_string(store.as_arena_ptr(), &mut output);
        }
        assert_eq!(output, format!("prefix:{}", paths.concat()));
    }

    #[test]
    fn filenames_are_borrowed_at_every_alignment() {
        for offset in 0..SIMD_CHUNK_BYTES {
            for name in [
                "x",
                "é",
                "file.rs",
                "sixteenbytes.txt",
                "filename_over_sixteen.rs",
            ] {
                let prefix = "d".repeat(offset);
                let path = format!("{prefix}{name}");
                let mut builder = ChunkedPathStoreBuilder::new(1);
                let string = builder.add_file_immediate(&path, offset as u16);
                let store = builder.finish();

                let filename = string.filename_str(store.as_arena_ptr());

                assert_eq!(filename, name);
                assert!(
                    word_bytes(store.indices())
                        .as_ptr_range()
                        .contains(&filename.as_ptr())
                );
            }
        }
    }

    #[test]
    fn test_chunked_string_long_path() {
        let path = "very/deeply/nested/directory/structure/with/many/levels/file.txt";
        let (store, strings, _files) = build_test_store(&[path]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        let mut buf = [0u8; 512];
        assert_eq!(cs.read_to_buf(arena, &mut buf), path);
        assert_eq!(cs.filename_str(arena), "file.txt");
    }

    #[test]
    fn test_chunked_string_clone() {
        let (store, strings, _files) = build_test_store(&["src/main.rs"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];
        let cs2 = cs.clone();

        let mut buf1 = [0u8; 512];
        let mut buf2 = [0u8; 512];
        assert_eq!(
            cs.read_to_buf(arena, &mut buf1),
            cs2.read_to_buf(arena, &mut buf2)
        );
    }

    #[test]
    fn test_chunked_string_full_path_roundtrip() {
        let paths = [
            "src/components/Button.tsx",
            "src/components/ui/DatePicker.tsx",
            "very/deeply/nested/directory/structure/file.txt",
            "Cargo.toml",
            "a.rs",
        ];
        let (store, strings, _files) = build_test_store(&paths);
        let arena = store.as_arena_ptr();

        for (i, expected) in paths.iter().enumerate() {
            let mut buf = [0u8; 512];
            let got = strings[i].read_to_buf(arena, &mut buf);
            assert_eq!(got, *expected, "full path roundtrip failed for file {i}");

            let mut ds = String::new();
            let mut fs = String::new();
            strings[i].write_dir_to(arena, &mut ds);
            strings[i].write_filename_to(arena, &mut fs);
            assert_eq!(
                format!("{ds}{fs}"),
                *expected,
                "dir+fname mismatch for file {i}"
            );
        }
    }
}
