use ahash::AHashMap;
use memmap2::Mmap;
use std::ops::Range;
use std::sync::Arc;
use zerocopy::{FromBytes, Immutable, KnownLayout};

/// SIMD chunk size in bytes (matches NEON/SSE2 register width).
/// This must stay in sync with neo_frizbee's internal chunk size.
pub(crate) const SIMD_CHUNK_BYTES: usize = 16;

#[derive(Clone, Copy)]
pub struct ArenaView<'a> {
    chunks: &'a [SimdChunk],
    indices: Option<&'a [u32]>,
}

impl<'a> ArenaView<'a> {
    pub(crate) fn new(chunks: &'a [SimdChunk], indices: &'a [u32]) -> Self {
        Self {
            chunks,
            indices: Some(indices),
        }
    }

    pub fn null() -> Self {
        Self {
            chunks: &[],
            indices: None,
        }
    }

    #[inline]
    pub(crate) fn is_null(self) -> bool {
        self.indices.is_none()
    }

    #[inline]
    pub fn as_ptr(self) -> *const u8 {
        self.indices
            .map_or(std::ptr::null(), |_| self.chunks.as_ptr().cast())
    }

    #[inline]
    fn chunk(self, index: u32) -> &'a [u8; SIMD_CHUNK_BYTES] {
        &self.chunks[index as usize].0
    }
}

impl std::fmt::Debug for ArenaView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArenaView")
            .field("chunks", &self.chunks.len())
            .finish()
    }
}

#[repr(C, align(16))]
#[derive(
    Clone, Copy, Default, FromBytes, Immutable, KnownLayout, rkyv::Archive, rkyv::Serialize,
)]
#[rkyv(attr(repr(align(16))))]
pub(crate) struct SimdChunk(pub(crate) [u8; SIMD_CHUNK_BYTES]);

impl std::fmt::Debug for SimdChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Show the actual bytes, trimming trailing zeros for readability
        let end = self.0.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
        write!(f, "SimdChunk({:?})", &self.0[..end])
    }
}

pub use crate::constants::PATH_BUF_SIZE;

/// Chunk pointer capacity needed for the longest path the platform allows.
pub(crate) const MAX_PATH_CHUNKS: usize = PATH_BUF_SIZE.div_ceil(SIMD_CHUNK_BYTES);

/// A path stored as a run of chunk indices in the owning store's flat index
/// table. 8 bytes; every read needs the store's `ArenaView`.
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
    pub fn chunk_count(&self) -> usize {
        chunks_needed(self.byte_len as usize)
    }

    #[inline]
    pub(crate) fn equals(&self, arena: ArenaView, other: &str) -> bool {
        if other.len() != self.byte_len as usize {
            return false;
        }
        self.indices(arena)
            .iter()
            .zip(other.as_bytes().chunks(SIMD_CHUNK_BYTES))
            .all(|(&index, expected)| &arena.chunk(index)[..expected.len()] == expected)
    }

    #[inline]
    pub(crate) fn common_suffix_len_ignore_ascii_case(
        &self,
        arena: ArenaView,
        other: &[u8],
    ) -> usize {
        let indices = self.indices(arena);
        let mut end = self.byte_len as usize;
        let mut matched = 0;
        while end > 0 && matched < other.len() {
            let chunk = (end - 1) / SIMD_CHUNK_BYTES;
            let len = end - chunk * SIMD_CHUNK_BYTES;
            let bytes = &arena.chunk(indices[chunk])[..len];
            for (&a, &b) in bytes
                .iter()
                .rev()
                .zip(other[..other.len() - matched].iter().rev())
            {
                if !a.eq_ignore_ascii_case(&b) {
                    return matched;
                }
                matched += 1;
            }
            end -= len;
        }
        matched
    }

    #[inline]
    pub(crate) fn has_extension(&self, arena: ArenaView, extension: &str) -> bool {
        let filename_len = (self.byte_len - self.filename_offset) as usize;
        if filename_len <= extension.len() + 1 {
            return false;
        }
        let dot = self.byte_len as usize - extension.len() - 1;
        let index = self.index_offset as usize + dot / SIMD_CHUNK_BYTES;
        let chunk = arena.chunk(arena.indices.unwrap_or_default()[index]);
        let offset = dot % SIMD_CHUNK_BYTES;
        if chunk[offset] != b'.' {
            return false;
        }
        if let Some(suffix) = chunk[offset + 1..].get(..extension.len()) {
            return suffix.eq_ignore_ascii_case(extension.as_bytes());
        }
        self.common_suffix_len_ignore_ascii_case(arena, extension.as_bytes()) == extension.len()
    }

    #[inline]
    fn indices<'a>(&self, arena: ArenaView<'a>) -> &'a [u32] {
        let start = self.index_offset as usize;
        &arena.indices.unwrap_or_default()[start..start + self.chunk_count()]
    }

    pub(crate) fn checked_str<'a>(
        &self,
        chunks: &[SimdChunk],
        indices: &[u32],
        buf: &'a mut [u8],
    ) -> Option<&'a str> {
        let start = self.index_offset as usize;
        let indices = indices.get(start..start.checked_add(self.chunk_count())?)?;
        let text = buf.get_mut(..self.byte_len as usize)?;
        for (out, &index) in text.chunks_mut(SIMD_CHUNK_BYTES).zip(indices) {
            out.copy_from_slice(&chunks.get(index as usize)?.0[..out.len()]);
        }
        std::str::from_utf8(text).ok()
    }

    #[inline]
    pub fn index_offset(&self) -> u32 {
        self.index_offset
    }

    #[inline]
    pub fn resolve_ptrs<'a>(
        &self,
        arena: ArenaView,
        buf: &'a mut [*const u8],
    ) -> Option<&'a [*const u8]> {
        let indices = self.indices(arena);
        // The matcher also receives the full byte length, so never pass a truncated list.
        let slots = buf.get_mut(..indices.len())?;
        for (slot, &idx) in slots.iter_mut().zip(indices) {
            *slot = arena.chunk(idx).as_ptr();
        }
        Some(slots)
    }

    #[inline]
    pub(crate) fn filename_bytes<'a>(
        &self,
        arena: ArenaView<'a>,
        scratch: &'a mut Vec<u8>,
    ) -> &'a [u8] {
        let start = self.filename_offset as usize;
        let offset = start % SIMD_CHUNK_BYTES;
        let len = self.byte_len as usize - start;
        if len == 0 {
            return &[];
        }
        let indices = &self.indices(arena)[start / SIMD_CHUNK_BYTES..];
        if let [index] = indices {
            return &arena.chunk(*index)[offset..offset + len];
        }
        let needed = indices.len() * SIMD_CHUNK_BYTES;
        if scratch.len() < needed {
            scratch.resize(needed, 0);
        }
        Self::copy_chunks(arena, indices, scratch);
        &scratch[offset..offset + len]
    }

    #[inline]
    pub(crate) fn filename_str<'a>(
        &self,
        arena: ArenaView<'a>,
        scratch: &'a mut Vec<u8>,
    ) -> &'a str {
        std::str::from_utf8(self.filename_bytes(arena, scratch)).expect("UTF-8 filename")
    }

    #[inline]
    fn copy_chunks(arena: ArenaView, indices: &[u32], out: &mut [u8]) {
        let (chunks, tail) = out.as_chunks_mut::<SIMD_CHUNK_BYTES>();
        for (dst, &index) in chunks.iter_mut().zip(indices) {
            *dst = *arena.chunk(index);
        }
        if !tail.is_empty()
            && let Some(&index) = indices.get(chunks.len())
        {
            tail.copy_from_slice(&arena.chunk(index)[..tail.len()]);
        }
    }

    #[inline]
    pub(crate) fn read_bytes<'a>(&self, arena: ArenaView, buf: &'a mut [u8]) -> &'a [u8] {
        Self::copy_chunks(arena, self.indices(arena), buf);
        &buf[..buf.len().min(self.byte_len as usize)]
    }

    #[inline]
    pub(crate) fn dir_name_key<'a>(
        &self,
        arena: ArenaView,
        buf: &'a mut [u8; PATH_BUF_SIZE],
    ) -> (&'a [u8], &'a [u8]) {
        self.read_bytes(arena, buf)
            .split_at(self.filename_offset as usize)
    }

    #[inline]
    pub fn read_to_buf<'a>(&self, arena: ArenaView, buf: &'a mut [u8]) -> &'a str {
        let out = self.read_bytes(arena, buf);
        // A short output buffer can end in the middle of a code point.
        std::str::from_utf8(out)
            .unwrap_or_else(|e| std::str::from_utf8(&out[..e.valid_up_to()]).unwrap())
    }

    #[inline]
    pub fn write_dir_to(&self, arena: ArenaView, out: &mut String) {
        self.write_range(arena, 0..self.filename_offset as usize, out);
    }

    #[inline]
    pub fn write_filename_to(&self, arena: ArenaView, out: &mut String) {
        self.write_range(
            arena,
            self.filename_offset as usize..self.byte_len as usize,
            out,
        );
    }

    #[inline]
    pub fn write_to_string(&self, arena: ArenaView, out: &mut String) {
        self.write_range(arena, 0..self.byte_len as usize, out);
    }

    #[inline]
    fn write_range(&self, arena: ArenaView, range: Range<usize>, out: &mut String) {
        let mut bytes = std::mem::take(out).into_bytes();
        bytes.clear();
        self.append_range(arena, range, &mut bytes);
        *out = String::from_utf8(bytes).expect("UTF-8 path segment");
    }

    #[inline]
    pub(crate) fn append_bytes(&self, arena: ArenaView, out: &mut Vec<u8>) {
        self.append_range(arena, 0..self.byte_len as usize, out);
    }

    #[inline]
    fn append_range(&self, arena: ArenaView, range: Range<usize>, out: &mut Vec<u8>) {
        if range.is_empty() {
            return;
        }
        let end = out.len() + range.len();
        let mut indices =
            &self.indices(arena)[range.start / SIMD_CHUNK_BYTES..chunks_needed(range.end)];
        let offset = range.start % SIMD_CHUNK_BYTES;
        out.reserve(indices.len() * SIMD_CHUNK_BYTES);
        if offset != 0 {
            out.extend_from_slice(&arena.chunk(indices[0])[offset..]);
            indices = &indices[1..];
        }
        for &index in indices {
            out.extend_from_slice(arena.chunk(index));
        }
        out.truncate(end);
    }
}

impl std::fmt::Debug for ChunkedString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkedString")
            .field("index_offset", &self.index_offset)
            .field("chunks", &self.chunk_count())
            .field("byte_len", &self.byte_len)
            .field("filename_offset", &self.filename_offset)
            .finish()
    }
}

#[inline]
const fn chunks_needed(byte_len: usize) -> usize {
    byte_len.div_ceil(SIMD_CHUNK_BYTES)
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
    pub fn empty() -> Self {
        Self::from_parts(Vec::new(), Vec::new())
    }

    pub fn from_parts(arena: Vec<SimdChunk>, indices: Vec<u32>) -> Self {
        Self::Owned { arena, indices }
    }

    pub fn chunks(&self) -> &[SimdChunk] {
        match self {
            Self::Owned { arena, .. } => arena,
            Self::Mapped { map, chunks, .. } => <[SimdChunk]>::ref_from_bytes(&map[chunks.clone()])
                .expect("aligned snapshot chunks"),
        }
    }

    pub fn indices(&self) -> &[u32] {
        match self {
            Self::Owned { indices, .. } => indices,
            Self::Mapped { map, words, .. } => {
                <[u32]>::ref_from_bytes(&map[words.clone()]).expect("aligned snapshot indices")
            }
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
    pub fn as_arena_ptr(&self) -> ArenaView<'_> {
        ArenaView::new(self.chunks(), self.indices())
    }
}

// Most paths fit into 64 bytes = 4 chunks; dedup keeps the arena well below that.
const EST_CHUNKS_PER_PATH: usize = 4;

/// At runtime the builder should be split out from the store after `finish()`.
#[derive(Clone, Debug)]
pub(crate) struct ChunkedPathStoreBuilder {
    arena: Vec<SimdChunk>,
    indices: Vec<u32>,
    chunk_dedup: AHashMap<[u8; SIMD_CHUNK_BYTES], u32>,
}

impl ChunkedPathStoreBuilder {
    pub fn new(estimated_files: usize) -> Self {
        let est_indices = estimated_files * EST_CHUNKS_PER_PATH;
        Self {
            arena: Vec::with_capacity(est_indices / 2),
            indices: Vec::with_capacity(est_indices),
            chunk_dedup: AHashMap::with_capacity(est_indices / 2),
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

    pub fn as_arena_ptr(&self) -> ArenaView<'_> {
        ArenaView::new(&self.arena, &self.indices)
    }

    /// Chunks + index table, like [`ChunkedPathStore::arena_bytes`]; the dedup
    /// table is transient and dropped by `finish`.
    pub fn heap_bytes(&self) -> usize {
        self.arena.len() * SIMD_CHUNK_BYTES + self.indices.len() * std::mem::size_of::<u32>()
    }

    /// Like [`add_file_immediate`] but for directory paths where the entire
    /// string is the "directory" portion (filename_offset == byte_len).
    pub fn add_dir_immediate(&mut self, dir_rel_path: &str) -> ChunkedString {
        self.add_file_immediate(dir_rel_path, dir_rel_path.len() as u16)
    }

    pub fn add_file_immediate(&mut self, rel_path: &str, filename_offset: u16) -> ChunkedString {
        let path_bytes = rel_path.as_bytes();
        let index_offset = self.indices.len() as u32;
        self.add_chunks(path_bytes);

        ChunkedString::new(index_offset, path_bytes.len() as u16, filename_offset)
    }

    // `parent` must be a byte prefix of `relative_path` already stored in this builder.
    pub(crate) fn add_file_with_parent(
        &mut self,
        relative_path: &str,
        parent: &ChunkedString,
    ) -> ChunkedString {
        let index_offset = self.indices.len() as u32;
        let parent_chunks = usize::from(parent.byte_len) / SIMD_CHUNK_BYTES;
        let parent_start = parent.index_offset as usize;
        debug_assert!(usize::from(parent.byte_len) <= relative_path.len());
        debug_assert!(parent.equals(
            self.as_arena_ptr(),
            &relative_path[..usize::from(parent.byte_len)]
        ));
        // Only complete parent chunks match; the boundary chunk also contains filename bytes.
        self.indices
            .extend_from_within(parent_start..parent_start + parent_chunks);
        self.add_chunks(&relative_path.as_bytes()[parent_chunks * SIMD_CHUNK_BYTES..]);

        ChunkedString::new(index_offset, relative_path.len() as u16, parent.byte_len)
    }

    fn add_chunks(&mut self, path_bytes: &[u8]) {
        for chunk in path_bytes.chunks(SIMD_CHUNK_BYTES) {
            let mut chunk_bytes = [0u8; SIMD_CHUNK_BYTES];
            chunk_bytes[..chunk.len()].copy_from_slice(chunk);

            let arena_idx = match self.chunk_dedup.get(&chunk_bytes) {
                Some(&idx) => idx,
                None => {
                    let idx = self.arena.len() as u32;
                    self.arena.push(SimdChunk(chunk_bytes));
                    self.chunk_dedup.insert(chunk_bytes, idx);
                    idx
                }
            };

            self.indices.push(arena_idx);
        }
    }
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
    fn unicode_at_each_chunk_and_buffer_boundary() {
        for len in 0..=SIMD_CHUNK_BYTES * 3 {
            let dir = format!("{}/", "a".repeat(len));
            let name = "☀️🙃.雪.txt";
            let path = format!("{dir}{name}");
            let (store, strings, _) = build_test_store(&[&path]);
            let item = &strings[0];
            let arena = store.as_arena_ptr();
            let mut output = String::new();
            item.write_filename_to(arena, &mut output);
            assert_eq!(output, name);
            item.write_dir_to(arena, &mut output);
            assert_eq!(output, dir);
            let mut buf = [0; 80];
            for cap in 0..=path.len() {
                assert_eq!(
                    item.read_to_buf(arena, &mut buf[..cap]),
                    &path[..path.floor_char_boundary(cap)]
                );
            }
        }
    }

    #[test]
    fn short_path_buffers_stop_at_a_character_boundary() {
        let (store, paths, _) = build_test_store(&["a/é.rs"]);
        let mut buf = [0; 3];
        assert_eq!(paths[0].read_to_buf(store.as_arena_ptr(), &mut buf), "a/");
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
    fn file_paths_reuse_complete_parent_chunks() {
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
                    assert_eq!(
                        (
                            actual_string.index_offset,
                            actual_string.byte_len,
                            actual_string.filename_offset,
                        ),
                        (
                            expected_string.index_offset,
                            expected_string.byte_len,
                            expected_string.filename_offset,
                        ),
                    );
                    paths.push((path, actual_string));
                }
            }
        }
        let expected = expected.finish();
        let actual = actual.finish();
        assert_eq!(actual.indices(), expected.indices());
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
            "src/.rs",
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
        assert!(store.unique_chunks() >= 2);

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
    fn test_chunked_string_resolve_ptrs() {
        let (store, strings, _files) = build_test_store(&["src/components/Button.tsx"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        let mut ptrs = [std::ptr::null::<u8>(); MAX_PATH_CHUNKS];
        assert!(cs.resolve_ptrs(arena, &mut ptrs[..1]).is_none());
        let resolved = cs.resolve_ptrs(arena, &mut ptrs).unwrap();
        assert_eq!(resolved.len(), 2); // 25 bytes = 2 chunks

        for (&ptr, &index) in resolved.iter().zip(cs.indices(arena)) {
            assert_eq!(ptr, store.chunks()[index as usize].0.as_ptr());
        }
    }

    #[test]
    fn test_resolve_ptrs_path_exceeding_512_bytes() {
        // Regression: a fixed 32-ptr buffer covered only 512 bytes while
        // PATH_BUF_SIZE (libc::PATH_MAX) allows longer paths, panicking with
        // "index out of bounds: the len is 32 but the index is 32"
        let mut path = String::new();
        while path.len() < 600 {
            path.push_str("deeply_nested_directory_segment/");
        }
        path.push_str("needle_file.rs");
        assert!(path.len() > 512 && path.len() < PATH_BUF_SIZE);

        let (store, strings, _files) = build_test_store(&[path.as_str()]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];
        assert!(cs.chunk_count() > 32, "path must span more than 32 chunks");

        let mut ptrs = [std::ptr::null::<u8>(); MAX_PATH_CHUNKS];
        let resolved = cs.resolve_ptrs(arena, &mut ptrs).unwrap();

        // Truncation is not acceptable either: it silently drops the tail of
        // the path (including the filename here) from fuzzy matching.
        assert_eq!(
            resolved.len(),
            cs.chunk_count(),
            "resolve_ptrs must resolve every chunk of a PATH_MAX-legal path"
        );

        for ((&ptr, &index), part) in resolved
            .iter()
            .zip(cs.indices(arena))
            .zip(path.as_bytes().chunks(SIMD_CHUNK_BYTES))
        {
            let bytes = &store.chunks()[index as usize].0;
            assert_eq!(ptr, bytes.as_ptr());
            assert_eq!(&bytes[..part.len()], part);
        }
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

        let mut scratch = Vec::new();
        let fname = cs.filename_str(arena, &mut scratch);
        assert_eq!(fname, "Button.tsx");
    }

    #[test]
    fn test_filename_str_chunk_aligned() {
        let path = "0123456789abcdef/file.txt";
        let (store, strings, _files) = build_test_store(&[path]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        assert_eq!(cs.filename_offset, 17);
        let mut scratch = Vec::new();
        let fname = cs.filename_str(arena, &mut scratch);
        assert_eq!(fname, "file.txt");
    }

    #[test]
    fn test_filename_str_root_file() {
        let (store, strings, _files) = build_test_store(&["Cargo.toml"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        assert_eq!(cs.filename_offset, 0);
        let mut scratch = Vec::new();
        let fname = cs.filename_str(arena, &mut scratch);
        assert_eq!(fname, "Cargo.toml");
    }

    #[test]
    fn chunked_equals_matches_string_equality() {
        for len in 0..=100 {
            let path = format!("{}é🦀", "x".repeat(len));
            let (store, strings, _) = build_test_store(&[&path, "src/lib.rs"]);
            let arena = store.as_arena_ptr();
            for other in [&path, "", "src/lib.rs", &format!("y{}é🦀", "x".repeat(len))] {
                assert_eq!(strings[0].equals(arena, other), path == other);
            }
            for index in 0..len {
                let mut other = path.clone().into_bytes();
                other[index] = b'y';
                assert!(!strings[0].equals(arena, &String::from_utf8(other).unwrap()));
            }
        }
        assert!(ChunkedString::empty().equals(ArenaView::null(), ""));
        assert!(!ChunkedString::empty().equals(ArenaView::null(), "x"));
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
        let mut output = b"prefix:".to_vec();
        for string in &strings {
            string.append_bytes(store.as_arena_ptr(), &mut output);
        }
        assert_eq!(output, format!("prefix:{}", paths.concat()).as_bytes());
    }

    #[test]
    fn filename_str_borrows_at_every_offset_within_a_chunk() {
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
                let mut scratch = Vec::new();
                let filename = string.filename_str(store.as_arena_ptr(), &mut scratch);

                assert_eq!(filename, name);
                assert_eq!(scratch.is_empty(), offset + name.len() <= SIMD_CHUNK_BYTES);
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
        assert_eq!(cs.chunk_count(), path.len().div_ceil(SIMD_CHUNK_BYTES));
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
