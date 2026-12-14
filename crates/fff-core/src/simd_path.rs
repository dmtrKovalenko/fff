use ahash::AHashMap;
use memmap2::Mmap;
use std::ops::Range;
use std::sync::Arc;

/// SIMD chunk size in bytes (matches NEON/SSE2 register width).
/// This must stay in sync with neo_frizbee's internal chunk size.
pub(crate) const SIMD_CHUNK_BYTES: usize = 16;

/// Read-only view of a path store: 16-byte chunk arena plus the flat table of
/// per-path chunk indices. Both point into the owning store.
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
#[derive(Clone, Copy)]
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

/// Chunk pointer capacity needed for the longest path the platform allows.
pub(crate) const MAX_PATH_CHUNKS: usize = PATH_BUF_SIZE.div_ceil(SIMD_CHUNK_BYTES);

/// A path stored as a run of chunk indices in the owning store's flat index
/// table. 8 bytes; every read needs the store's `ArenaPtr`.
#[derive(Clone, PartialEq, Eq, Hash)]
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
    pub(crate) fn equals(&self, arena: ArenaPtr, other: &str) -> bool {
        if other.len() != self.byte_len as usize {
            return false;
        }
        self.indices(arena)
            .iter()
            .zip(other.as_bytes().chunks(SIMD_CHUNK_BYTES))
            .all(|(&index, expected)| {
                let actual =
                    unsafe { core::slice::from_raw_parts(arena.chunk_ptr(index), expected.len()) };
                actual == expected
            })
    }

    #[inline]
    pub(crate) fn common_suffix_len_ignore_ascii_case(
        &self,
        arena: ArenaPtr,
        other: &[u8],
    ) -> usize {
        let indices = self.indices(arena);
        let mut end = self.byte_len as usize;
        let mut matched = 0;
        while end > 0 && matched < other.len() {
            let chunk = (end - 1) / SIMD_CHUNK_BYTES;
            let len = end - chunk * SIMD_CHUNK_BYTES;
            let bytes =
                unsafe { core::slice::from_raw_parts(arena.chunk_ptr(indices[chunk]), len) };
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
    pub(crate) fn has_extension(&self, arena: ArenaPtr, extension: &str) -> bool {
        let filename_len = (self.byte_len - self.filename_offset) as usize;
        if filename_len <= extension.len() + 1 {
            return false;
        }
        let dot = self.byte_len as usize - extension.len() - 1;
        let chunk = self.indices(arena)[dot / SIMD_CHUNK_BYTES];
        let byte = unsafe { *arena.chunk_ptr(chunk).add(dot % SIMD_CHUNK_BYTES) };
        byte == b'.'
            && self.common_suffix_len_ignore_ascii_case(arena, extension.as_bytes())
                == extension.len()
    }

    #[inline]
    fn indices<'a>(&self, arena: ArenaPtr) -> &'a [u32] {
        let count = self.chunk_count();
        if count == 0 {
            return &[];
        }
        unsafe { core::slice::from_raw_parts(arena.indices.add(self.index_offset as usize), count) }
    }

    #[inline]
    pub fn index_offset(&self) -> u32 {
        self.index_offset
    }

    #[inline]
    pub fn resolve_ptrs<'a>(&self, arena: ArenaPtr, buf: &'a mut [*const u8]) -> &'a [*const u8] {
        let indices = self.indices(arena);
        let count = indices.len().min(buf.len());
        for (slot, &idx) in buf.iter_mut().zip(&indices[..count]) {
            *slot = arena.chunk_ptr(idx);
        }
        &buf[..count]
    }

    #[inline]
    fn write_slice_to_vec(
        indices: &[u32],
        arena: ArenaPtr,
        offset_in_chunk: usize,
        len: usize,
        vec: &mut Vec<u8>,
    ) {
        let mut written = 0usize;
        for (i, &idx) in indices.iter().enumerate() {
            let chunk_bytes =
                unsafe { core::slice::from_raw_parts(arena.chunk_ptr(idx), SIMD_CHUNK_BYTES) };
            let start = if i == 0 { offset_in_chunk } else { 0 };
            let end = SIMD_CHUNK_BYTES.min(start + (len - written));
            vec.extend_from_slice(&chunk_bytes[start..end]);
            written += end - start;
        }
    }

    #[inline]
    pub(crate) fn filename_str<'a>(&'a self, arena: ArenaPtr, scratch: &'a mut String) -> &'a str {
        let fname_offset = self.filename_offset as usize;
        let fname_len = self.byte_len as usize - fname_offset;
        if fname_len == 0 {
            return "";
        }

        let indices = self.indices(arena);
        let start_chunk = fname_offset / SIMD_CHUNK_BYTES;
        let offset_in_chunk = fname_offset % SIMD_CHUNK_BYTES;

        if offset_in_chunk + fname_len <= SIMD_CHUNK_BYTES {
            let ptr = arena.chunk_ptr(indices[start_chunk]);
            let slice = unsafe { core::slice::from_raw_parts(ptr.add(offset_in_chunk), fname_len) };
            return unsafe { core::str::from_utf8_unchecked(slice) };
        }

        self.write_filename_to(arena, scratch);
        scratch
    }

    /// Truncates at `buf.len()` if exceeded -- use `[u8; PATH_BUF_SIZE]` to avoid.
    #[inline]
    pub fn read_to_buf<'a>(&self, arena: ArenaPtr, buf: &'a mut [u8]) -> &'a str {
        let total = (self.byte_len as usize).min(buf.len());
        let indices = self.indices(arena);
        let chunks_to_copy = total.div_ceil(SIMD_CHUNK_BYTES).min(indices.len());

        for (i, &idx) in indices[..chunks_to_copy].iter().enumerate() {
            let dst_offset = i * SIMD_CHUNK_BYTES;
            let take = SIMD_CHUNK_BYTES.min(total - dst_offset);

            unsafe {
                core::ptr::copy_nonoverlapping(
                    arena.chunk_ptr(idx),
                    buf.as_mut_ptr().add(dst_offset),
                    take,
                );
            }
        }

        // A shorter caller-owned buffer can end in the middle of a code point.
        let len = if total < self.byte_len as usize {
            core::str::from_utf8(&buf[..total]).map_or_else(|error| error.valid_up_to(), str::len)
        } else {
            total
        };
        unsafe { core::str::from_utf8_unchecked(&buf[..len]) }
    }

    #[inline]
    pub fn write_dir_to(&self, arena: ArenaPtr, out: &mut String) {
        out.clear();

        let dir_len = self.filename_offset as usize;
        out.reserve(dir_len);
        let indices = self.indices(arena);
        let dir_chunks = chunks_needed(dir_len).min(indices.len());
        let vec = unsafe { out.as_mut_vec() };
        for (i, &idx) in indices[..dir_chunks].iter().enumerate() {
            let take = SIMD_CHUNK_BYTES.min(dir_len - i * SIMD_CHUNK_BYTES);
            vec.extend_from_slice(unsafe {
                core::slice::from_raw_parts(arena.chunk_ptr(idx), take)
            });
        }
    }

    #[inline]
    pub fn write_filename_to(&self, arena: ArenaPtr, out: &mut String) {
        out.clear();

        let fname_offset = self.filename_offset as usize;
        let fname_len = self.byte_len as usize - fname_offset;
        out.reserve(fname_len);
        let indices = self.indices(arena);
        let start_chunk = fname_offset / SIMD_CHUNK_BYTES;
        let offset_in_chunk = fname_offset % SIMD_CHUNK_BYTES;
        let needed_chunks = chunks_needed(offset_in_chunk + fname_len);
        Self::write_slice_to_vec(
            &indices[start_chunk..start_chunk + needed_chunks],
            arena,
            offset_in_chunk,
            fname_len,
            unsafe { out.as_mut_vec() },
        );
    }

    #[inline]
    pub fn write_to_string(&self, arena: ArenaPtr, out: &mut String) {
        out.clear();
        self.append_to_string(arena, out);
    }

    pub(crate) fn append_to_string(&self, arena: ArenaPtr, out: &mut String) {
        let total = self.byte_len as usize;
        if total == 0 {
            return;
        }
        out.reserve(total);
        let vec = unsafe { out.as_mut_vec() };
        for (i, &idx) in self.indices(arena).iter().enumerate() {
            let take = SIMD_CHUNK_BYTES.min(total - i * SIMD_CHUNK_BYTES);
            vec.extend_from_slice(unsafe {
                core::slice::from_raw_parts(arena.chunk_ptr(idx), take)
            });
        }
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
    if byte_len == 0 {
        0
    } else {
        byte_len.div_ceil(SIMD_CHUNK_BYTES)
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
    pub fn empty() -> Self {
        Self::from_parts(Vec::new(), Vec::new())
    }

    pub fn from_parts(arena: Vec<SimdChunk>, indices: Vec<u32>) -> Self {
        Self::Owned { arena, indices }
    }

    pub fn chunks(&self) -> &[SimdChunk] {
        match self {
            Self::Owned { arena, .. } => arena,
            // SAFETY: SimdChunk accepts all bit patterns. The snapshot header aligns this section to 16.
            Self::Mapped { map, chunks, .. } => unsafe {
                map[chunks.clone()].align_to::<SimdChunk>().1
            },
        }
    }

    pub fn indices(&self) -> &[u32] {
        match self {
            Self::Owned { indices, .. } => indices,
            // SAFETY: all u32 bit patterns are valid. The index section follows whole aligned chunks.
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

    // Reopens a sealed store: rebuilds the dedup table from its chunks so new
    // paths keep sharing prefixes with the existing ones.
    pub fn from_store(store: ChunkedPathStore, extra_files: usize) -> Self {
        let (mut arena, mut indices) = match store {
            ChunkedPathStore::Owned { arena, indices } => (arena, indices),
            mapped => (mapped.chunks().to_vec(), mapped.indices().to_vec()),
        };
        let extra = extra_files * EST_CHUNKS_PER_PATH;
        arena.reserve(extra / 2);
        indices.reserve(extra);
        let mut chunk_dedup = AHashMap::with_capacity(arena.len() + extra / 2);
        for (idx, chunk) in arena.iter().enumerate() {
            chunk_dedup.entry(chunk.0).or_insert(idx as u32);
        }

        Self {
            arena,
            indices,
            chunk_dedup,
        }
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
        let resolved = cs.resolve_ptrs(arena, &mut ptrs);
        assert_eq!(resolved.len(), 2); // 25 bytes = 2 chunks

        // Verify we can read back the bytes
        let mut reconstructed = Vec::new();
        for (i, &ptr) in resolved.iter().enumerate() {
            let chunk = unsafe { std::slice::from_raw_parts(ptr, SIMD_CHUNK_BYTES) };
            let start = i * SIMD_CHUNK_BYTES;
            let take = SIMD_CHUNK_BYTES.min(25 - start);
            reconstructed.extend_from_slice(&chunk[..take]);
        }
        assert_eq!(
            std::str::from_utf8(&reconstructed).unwrap(),
            "src/components/Button.tsx"
        );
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
        let resolved = cs.resolve_ptrs(arena, &mut ptrs);

        // Truncation is not acceptable either: it silently drops the tail of
        // the path (including the filename here) from fuzzy matching.
        assert_eq!(
            resolved.len(),
            cs.chunk_count(),
            "resolve_ptrs must resolve every chunk of a PATH_MAX-legal path"
        );

        let total = cs.byte_len as usize;
        let mut reconstructed = Vec::with_capacity(total);
        for (i, &ptr) in resolved.iter().enumerate() {
            let take = SIMD_CHUNK_BYTES.min(total - i * SIMD_CHUNK_BYTES);
            reconstructed.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, take) });
        }
        assert_eq!(std::str::from_utf8(&reconstructed).unwrap(), path);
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

        let mut scratch = String::new();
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
        let mut scratch = String::new();
        let fname = cs.filename_str(arena, &mut scratch);
        assert_eq!(fname, "file.txt");
    }

    #[test]
    fn test_filename_str_root_file() {
        let (store, strings, _files) = build_test_store(&["Cargo.toml"]);
        let arena = store.as_arena_ptr();
        let cs = &strings[0];

        assert_eq!(cs.filename_offset, 0);
        let mut scratch = String::new();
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
                let mut scratch = String::new();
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
