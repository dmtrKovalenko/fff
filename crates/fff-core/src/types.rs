use std::borrow::Cow;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "windows"))]
mod cache;
use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering};

#[cfg(not(target_os = "windows"))]
use crate::constants::{FRESH_MMAP_THRESHOLD, MMAP_THRESHOLD};
use crate::constants::{MAX_CACHED_CONTENT_BYTES, MAX_FFFILE_SIZE, PATH_BUF_SIZE};
use crate::index::constraints::Constrainable;
use crate::index::layers::{LAYER_MASK, LAYER_SHIFT, LayerId};
use crate::query_tracker::QueryMatchEntry;
use crate::simd_path::ArenaPtr;
use fff_query_parser::{FFFQuery, FuzzyQuery, Location};

/// Different sources of the string storage used by FFF
/// implements as a deduplicated 16-bytes alined heap
/// can be stored in RAM or on disk
pub trait FFFStringStorage {
    /// A picker returns a null arena if a clone no longer resolves in its layer.
    fn arena_for(&self, file: &FileItem) -> ArenaPtr;

    /// A picker returns a null arena for an unresolvable directory clone.
    fn arena_for_dir(&self, dir: &DirItem) -> ArenaPtr {
        self.arena_for_layer(dir.layer_id())
    }

    /// The base arena (scan-time paths).
    fn base_arena(&self) -> ArenaPtr;
    /// The overflow arena (paths added after the last full scan).
    fn overflow_arena(&self) -> ArenaPtr;

    /// Arena backing a specific index layer. The default collapses the layer
    /// stack onto the legacy base/overflow split.
    fn arena_for_layer(&self, layer: LayerId) -> ArenaPtr {
        if layer == 0 {
            self.base_arena()
        } else {
            self.overflow_arena()
        }
    }
}

impl FFFStringStorage for ArenaPtr {
    #[inline]
    fn arena_for(&self, _file: &FileItem) -> ArenaPtr {
        *self
    }

    #[inline]
    fn base_arena(&self) -> ArenaPtr {
        *self
    }

    #[inline]
    fn overflow_arena(&self) -> ArenaPtr {
        *self
    }
}

pub trait FileSliceExt {
    fn live_count(&self) -> usize;
}

impl FileSliceExt for [FileItem] {
    #[inline]
    fn live_count(&self) -> usize {
        self.iter().filter(|f| !f.is_deleted()).count()
    }
}

pub struct FileItemFlags;

impl FileItemFlags {
    pub const BINARY: u8 = 1 << 0;
    /// Tombstone: file was deleted but index slot is preserved so
    /// bigram indices for other files stay valid.
    pub const DELETED: u8 = 1 << 1;
    /// Mask for files owned by any overlay.
    pub const OVERFLOW: u8 = 1 << 2;
}

pub struct DirFlags;

impl DirFlags {
    pub const OVERFLOW: u8 = 1 << 0;
    pub const DELETED: u8 = 1 << 1;
}

/// A directory in the file index. Copy its path before mutating its picker
/// if the path must outlive the index generation.
#[derive(Debug)]
pub struct DirItem {
    flags: u8,
    pub(crate) path: crate::simd_path::ChunkedString,
    /// Byte offset where the last path segment begins (e.g. for `src/components/`
    /// this is 4, pointing to `components/`). Used for dirname-bonus scoring.
    last_segment_offset: u16,
    /// Maximum `access_frecency_score` among direct child files.
    /// Atomic so parallel frecency updates can write directly without juggling.
    max_access_frecency: AtomicI32,
}

impl Clone for DirItem {
    fn clone(&self) -> Self {
        Self {
            flags: self.flags,
            path: self.path.clone(),
            last_segment_offset: self.last_segment_offset,
            max_access_frecency: AtomicI32::new(self.max_access_frecency()),
        }
    }
}

impl DirItem {
    #[inline(always)]
    pub fn is_overflow(&self) -> bool {
        self.flags & DirFlags::OVERFLOW != 0
    }

    #[inline(always)]
    pub fn is_deleted(&self) -> bool {
        self.flags & DirFlags::DELETED != 0
    }

    /// Marks the dir deleted/restored. Returns `true` when the state changed.
    pub(crate) fn set_deleted(&mut self, deleted: bool) -> bool {
        if self.is_deleted() == deleted {
            return false;
        }
        if deleted {
            self.flags |= DirFlags::DELETED;
        } else {
            self.flags &= !DirFlags::DELETED;
        }
        true
    }

    pub(crate) fn new(path: crate::simd_path::ChunkedString, last_segment_offset: u16) -> Self {
        Self {
            path,
            flags: 0,
            last_segment_offset,
            max_access_frecency: AtomicI32::new(0),
        }
    }

    /// A dir appended after the initial scan; its path lives in the arena of
    /// overlay layer `layer`.
    pub(crate) fn new_in_layer(
        path: crate::simd_path::ChunkedString,
        last_segment_offset: u16,
        layer: LayerId,
    ) -> Self {
        Self {
            path,
            flags: DirFlags::OVERFLOW | ((layer << LAYER_SHIFT) & LAYER_MASK),
            last_segment_offset,
            max_access_frecency: AtomicI32::new(0),
        }
    }

    /// Arena layer owning this dir's path. `0` is the base scan.
    #[inline(always)]
    pub(crate) fn layer_id(&self) -> LayerId {
        (self.flags & LAYER_MASK) >> LAYER_SHIFT
    }

    pub(crate) fn set_layer(&mut self, layer: LayerId) {
        self.flags = (self.flags & !LAYER_MASK) | ((layer << LAYER_SHIFT) & LAYER_MASK);
        if layer == 0 {
            self.flags &= !DirFlags::OVERFLOW;
        } else {
            self.flags |= DirFlags::OVERFLOW;
        }
    }

    /// Byte offset of the last path segment within the directory path.
    #[inline]
    pub fn last_segment_offset(&self) -> u16 {
        self.last_segment_offset
    }

    /// Current max access frecency score.
    #[inline]
    pub fn max_access_frecency(&self) -> i32 {
        self.max_access_frecency.load(Ordering::Relaxed)
    }

    /// Atomically update the directory's frecency score if the given score is larger.
    /// Safe to call from parallel threads.
    #[inline]
    pub fn update_frecency_if_larger(&self, score: i32) {
        self.max_access_frecency.fetch_max(score, Ordering::Relaxed);
    }

    /// Reset frecency to zero (used before full recomputation).
    #[inline]
    pub fn reset_frecency(&self) {
        self.max_access_frecency.store(0, Ordering::Relaxed);
    }

    pub(crate) fn read_relative_path<'a>(&self, arena: ArenaPtr, buf: &'a mut [u8]) -> &'a str {
        self.path.read_to_buf(arena, buf)
    }

    /// Relative dir path as owned String (cold path).
    pub fn relative_path(&self, arena: impl FFFStringStorage) -> String {
        let mut out = String::new();
        let arena = arena.arena_for_dir(self);
        if !arena.as_ptr().is_null() {
            self.path.write_to_string(arena, &mut out);
        }
        out
    }

    /// Write the last segment (dirname) of this directory path to `out`.
    pub fn write_dir_name(&self, arena: ArenaPtr, out: &mut String) {
        out.clear();
        let total = self.path.byte_len as usize;
        let offset = self.last_segment_offset as usize;
        if offset >= total || arena.as_ptr().is_null() {
            return;
        }
        // Read the full path, then slice from last_segment_offset
        let mut buf = [0u8; PATH_BUF_SIZE];
        let full = self.path.read_to_buf(arena, &mut buf);
        out.push_str(&full[offset..]);
    }

    /// The dirname (last segment) as an owned String. Cold path.
    pub fn dir_name(&self, arena: impl FFFStringStorage) -> String {
        let mut out = String::new();
        self.write_dir_name(arena.arena_for_dir(self), &mut out);
        out
    }

    /// A path = base_path + "/" + relative. Cold path, allocates.
    pub fn absolute_path(&self, arena: impl FFFStringStorage, base_path: &Path) -> PathBuf {
        let arena = arena.arena_for_dir(self);
        if arena.as_ptr().is_null() {
            return PathBuf::new();
        }
        let rel = self.relative_path(arena);
        if rel.is_empty() {
            base_path.to_path_buf()
        } else {
            base_path.join(&rel)
        }
    }
}

impl Constrainable for DirItem {
    #[inline]
    fn write_file_name(&self, arena: ArenaPtr, out: &mut String) {
        // For dirs, the "file name" equivalent is the last path segment
        self.write_dir_name(arena, out);
    }

    #[inline]
    fn write_relative_path(&self, arena: ArenaPtr, out: &mut String) {
        self.path.write_to_string(arena, out);
    }

    #[inline]
    fn git_status(&self) -> Option<crate::git::Status> {
        None
    }

    #[inline]
    fn layer_id(&self) -> LayerId {
        DirItem::layer_id(self)
    }
}

/// A file in the index. Copy its path before mutating its picker if the
/// path must outlive the index generation.
#[derive(Debug)]
pub struct FileItem {
    pub size: u64,
    pub modified: u64,
    pub access_frecency_score: i16,
    pub modification_frecency_score: i16,
    pub git_recency_score: i16,
    pub git_status: Option<crate::git::Status>,
    pub(crate) path: crate::simd_path::ChunkedString,
    pub(crate) parent_dir_index: u32,
    flags: AtomicU8,
    // Bit 0 marks a deferred stat, 2–3 select the layer, 4–7 identify the language.
    state: u8,
    #[cfg(not(target_os = "windows"))]
    content: cache::Handle,
}

#[cfg(not(target_os = "windows"))]
impl Drop for FileItem {
    fn drop(&mut self) {
        self.content.clear();
    }
}

impl Clone for FileItem {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            parent_dir_index: self.parent_dir_index,
            size: self.size,
            modified: self.modified,
            access_frecency_score: self.access_frecency_score,
            modification_frecency_score: self.modification_frecency_score,
            git_recency_score: self.git_recency_score,
            git_status: self.git_status,
            state: self.state,
            flags: AtomicU8::new(self.flags.load(Ordering::Relaxed)),
            // on clone we have to reset the content cache
            #[cfg(not(target_os = "windows"))]
            content: cache::Handle::empty(),
        }
    }
}

/// Single-block read used by the binary classifier. Most binaries reveal a
/// NUL byte within the first filesystem block, so 16 KB lets one read settle
/// the classification for typical files while keeping the scratch buffer
/// small enough to live on the stack.
pub const BINARY_CLASSIFICATION_CHUNK_SIZE: usize = 16 * 1024;

/// A file is treated as binary if any NUL byte appears in the scanned prefix.
#[inline]
pub(crate) fn detect_binary_content(content: &[u8]) -> bool {
    memchr::memchr(0, content).is_some()
}

impl FileItem {
    pub fn new_raw(
        filename_start: u16,
        size: u64,
        modified: u64,
        git_status: Option<crate::git::Status>,
        is_binary: bool,
    ) -> Self {
        let mut flags = 0u8;
        if is_binary {
            flags |= FileItemFlags::BINARY;
        }

        let mut path = crate::simd_path::ChunkedString::empty();
        path.filename_offset = filename_start;

        Self {
            path,
            parent_dir_index: u32::MAX,
            size,
            modified,
            access_frecency_score: 0,
            modification_frecency_score: 0,
            git_recency_score: 0,
            git_status,
            flags: AtomicU8::new(flags),
            state: 0,
            #[cfg(not(target_os = "windows"))]
            content: cache::Handle::empty(),
        }
    }

    /// Returns an absolute path of the file
    pub fn absolute_path(&self, arena: impl FFFStringStorage, base_path: &Path) -> PathBuf {
        let mut buf = [0u8; PATH_BUF_SIZE];
        let arena = arena.arena_for(self);
        if arena.as_ptr().is_null() {
            return PathBuf::new();
        }
        let rel = self.path.read_to_buf(arena, &mut buf);
        base_path.join(rel)
    }

    pub(crate) fn prepare_for_restore(&mut self, arena: ArenaPtr, scratch: &mut String) {
        // Content may differ between worktrees. Grep checks the current bytes on demand.
        self.set_size_needs_stat(true);
        if self.is_binary() {
            let name = self.path.filename_str(arena, scratch);
            self.set_binary(crate::file_picker::restored_binary_hint(name));
        }
        self.git_status = None;
        self.git_recency_score = 0;
        self.access_frecency_score = 0;
        self.modification_frecency_score = 0;
    }

    pub(crate) fn set_path(&mut self, path: crate::simd_path::ChunkedString) {
        self.path = path;
    }

    pub fn dir_str(&self, arena: impl FFFStringStorage) -> String {
        let mut s = String::with_capacity(64);
        let arena = arena.arena_for(self);
        if !arena.as_ptr().is_null() {
            self.path.write_dir_to(arena, &mut s);
        }
        s
    }

    pub(crate) fn write_dir_str(&self, arena: ArenaPtr, out: &mut String) {
        self.path.write_dir_to(arena, out);
    }

    pub fn file_name(&self, arena: impl FFFStringStorage) -> String {
        let mut s = String::with_capacity(32);
        let arena = arena.arena_for(self);
        if !arena.as_ptr().is_null() {
            self.path.write_filename_to(arena, &mut s);
        }
        s
    }

    pub(crate) fn write_file_name_from_arena(&self, arena: ArenaPtr, out: &mut String) {
        self.path.write_filename_to(arena, out);
    }

    pub fn relative_path(&self, arena: impl FFFStringStorage) -> String {
        let mut s = String::with_capacity(64);
        let arena = arena.arena_for(self);
        if !arena.as_ptr().is_null() {
            self.path.write_to_string(arena, &mut s);
        }
        s
    }

    pub fn relative_path_len(&self) -> usize {
        self.path.byte_len as usize
    }

    pub fn filename_offset_in_relative_path(&self) -> usize {
        self.path.filename_offset as usize
    }

    pub(crate) fn relative_path_eq(&self, arena: ArenaPtr, other: &str) -> bool {
        self.path.equals(arena, other)
    }

    pub(crate) fn relative_path_starts_with(&self, arena: ArenaPtr, prefix: &str) -> bool {
        let mut buf = [0u8; PATH_BUF_SIZE];
        let path = self.path.read_to_buf(arena, &mut buf);
        path.starts_with(prefix)
    }

    /// Uses the caller's stack buffer when the complete path fits.
    pub(crate) fn write_absolute_path<'a>(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        buf: &'a mut [u8; PATH_BUF_SIZE],
    ) -> Cow<'a, Path> {
        let base = base_path.as_os_str().as_encoded_bytes();
        let sep = !base.is_empty() && !base.ends_with(&[std::path::MAIN_SEPARATOR as u8]);
        let start = base.len() + usize::from(sep);
        if start + self.relative_path_len() > buf.len() {
            let relative = self.relative_path(arena);
            #[cfg(windows)]
            let relative = relative.replace('/', "\\");
            return Cow::Owned(base_path.join(relative));
        }
        buf[..base.len()].copy_from_slice(base);
        if sep {
            buf[base.len()] = std::path::MAIN_SEPARATOR as u8;
        }
        let len = self.path.read_to_buf(arena, &mut buf[start..]).len();
        let end = start + len;
        crate::path_utils::nativize_slashes_in_place(&mut buf[start..end]);
        // SAFETY: the native-encoded base and UTF-8 relative path are joined
        // at an ASCII separator. The base can contain non-Unicode OS bytes.
        Cow::Borrowed(Path::new(unsafe {
            OsStr::from_encoded_bytes_unchecked(&buf[..end])
        }))
    }

    /// Write the relative path into `buf` and NUL-terminate, returning
    /// a `&CStr`. Fixed-size array so the buffer is stack-allocatable.
    ///
    /// Paired with a parent-directory fd this eliminates the per-file
    /// absolute-path memcpy: `openat(dir_fd, cstr.as_ptr(), O_RDONLY)`
    /// resolves the name relative to `dir_fd`. Unix-only.
    #[cfg(unix)]
    pub(crate) fn write_relative_cstr<'a>(
        &self,
        arena: ArenaPtr,
        buf: &'a mut [u8; PATH_BUF_SIZE],
    ) -> &'a std::ffi::CStr {
        // Reserve the last byte for the NUL terminator.
        let rel = self.path.read_to_buf(arena, &mut buf[..PATH_BUF_SIZE - 1]);
        let n = rel.len();
        buf[n] = 0;
        // SAFETY: `buf[..=n]` ends with the NUL we just wrote and
        // filesystem paths never contain interior NULs.
        unsafe { std::ffi::CStr::from_bytes_with_nul_unchecked(&buf[..=n]) }
    }

    #[inline]
    pub fn total_frecency_score(&self) -> i32 {
        self.access_frecency_score as i32 + self.modification_frecency_score as i32
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn is_likely_hot(&self) -> bool {
        self.access_frecency_score > 0 || self.git_status.is_some()
    }

    // On an incomplete read, return the current size for the unfiltered search path.
    pub(crate) fn read_for_index(
        &self,
        base_path: &Path,
        arena: ArenaPtr,
        base_dir: Option<&std::fs::File>,
        buf: &mut [u8],
    ) -> Result<(), u64> {
        let mut file = self
            .open_for_search(arena, base_path, base_dir)
            .ok_or(self.size)?;
        if file.read_exact(buf).is_ok() && matches!(file.read(&mut [0]), Ok(0)) {
            return Ok(());
        }
        Err(file.metadata().map_or(self.size, |m| m.len()))
    }

    pub(crate) fn mark_definition_language(&mut self, filename: &str) {
        self.set_definition_language(crate::definition::Language::from_filename(filename) as u8);
    }

    pub(crate) fn definition_language(&self) -> u8 {
        self.state >> 4
    }

    pub(crate) fn set_definition_language(&mut self, language: u8) {
        self.state = (self.state & 0x0f) | (language << 4);
    }

    /// Classify a returned match using the language recorded during indexing.
    /// Lines longer than 256 bytes are not classified as definitions.
    pub fn is_definition_match(&self, line: &str, ranges: &[(u32, u32)]) -> bool {
        self.classify_definition_match(line.as_bytes(), ranges, false)
    }

    pub(crate) fn classify_definition_match(
        &self,
        line: &[u8],
        ranges: &[(u32, u32)],
        fuzzy: bool,
    ) -> bool {
        let flags = self.flags.load(Ordering::Relaxed);
        flags & (FileItemFlags::BINARY | FileItemFlags::DELETED) == 0
            && crate::definition::is_definition_match(
                self.definition_language(),
                line,
                ranges,
                fuzzy,
            )
    }

    #[inline]
    pub(crate) fn supports_definitions(&self) -> bool {
        self.definition_language() != 0
    }

    #[inline]
    pub fn is_binary(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FileItemFlags::BINARY != 0
    }

    #[inline]
    pub fn set_binary(&self, val: bool) {
        if val {
            self.flags
                .fetch_or(FileItemFlags::BINARY, Ordering::Relaxed);
        } else {
            self.flags
                .fetch_and(!FileItemFlags::BINARY, Ordering::Relaxed);
        }
    }

    /// Chunked classifier of the binary content of the file chunk by chunk
    /// accepts path which to reuse the allocated buffer for absolute path read
    pub(crate) fn detect_binary_per_byte(&self, path: &Path, chunk: &mut [u8]) {
        if self.is_binary() || self.size == 0 {
            return;
        }

        let Ok(file) = std::fs::OpenOptions::new()
            .write(false)
            .read(true)
            .open(path)
        else {
            tracing::error!(path = ?path.display(), "Failed to open indexed file");
            return;
        };
        // only classify the first MAX_FFFILE_SIZE bytes, never read large files to EOF
        let mut file = file.take(MAX_FFFILE_SIZE);

        loop {
            match file.read(chunk) {
                Ok(0) => break,
                Err(e) => {
                    tracing::error!(?e, "Failed to read file chunk");
                    break;
                }
                Ok(n) => {
                    if detect_binary_content(&chunk[..n]) {
                        self.set_binary(true);
                        break;
                    }
                }
            }
        }
    }

    #[inline]
    pub fn is_deleted(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FileItemFlags::DELETED != 0
    }

    #[inline]
    #[doc(hidden)]
    /// Don't use it, use FilePicker::delete_file
    pub fn set_deleted(&self, val: bool) {
        if val {
            self.flags
                .fetch_or(FileItemFlags::DELETED, Ordering::Relaxed);
        } else {
            self.flags
                .fetch_and(!FileItemFlags::DELETED, Ordering::Relaxed);
        }
    }

    /// Returns true when this file belongs to an overlay.
    #[inline]
    pub fn is_overflow(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FileItemFlags::OVERFLOW != 0
    }

    /// Sets the legacy overflow flag without changing the backing path arena.
    pub fn set_overflow(&self, val: bool) {
        if val {
            self.flags
                .fetch_or(FileItemFlags::OVERFLOW, Ordering::Relaxed);
        } else {
            self.flags
                .fetch_and(!FileItemFlags::OVERFLOW, Ordering::Relaxed);
        }
    }

    const NEEDS_STAT: u8 = 1;

    pub(crate) fn size_needs_stat(&self) -> bool {
        self.state & Self::NEEDS_STAT != 0
    }
    pub(crate) fn set_size_needs_stat(&mut self, value: bool) {
        self.state = (self.state & !Self::NEEDS_STAT) | u8::from(value);
    }

    /// Arena layer owning this file's path. `0` is the base scan, higher ids
    /// are overlay layers stacked in creation order.
    #[inline(always)]
    pub(crate) fn layer_id(&self) -> LayerId {
        (self.state & LAYER_MASK) >> LAYER_SHIFT
    }

    /// Moves the file onto `layer`. Only the picker may call this — the path
    /// indices must already point into that layer's arena.
    #[inline]
    pub(crate) fn set_layer(&mut self, layer: LayerId) {
        debug_assert!((layer as usize) < crate::MAX_INDEX_LAYERS);
        self.state = (self.state & !LAYER_MASK) | (layer << LAYER_SHIFT);
        let flags = self.flags.get_mut();
        if layer == 0 {
            *flags &= !FileItemFlags::OVERFLOW;
        } else {
            *flags |= FileItemFlags::OVERFLOW;
        }
    }
}

impl FileItem {
    /// Invalidate the cached mmap content, has to be called every time the file is updated.
    ///
    /// Call this when the background watcher detects that the file has been modified.
    /// On Unix, a file that is truncated while mapped can cause SIGBUS. On Windows,
    /// the stale buffer simply won't reflect the new contents. In both cases,
    /// invalidating ensures a fresh read on the next access.
    #[cfg(not(target_os = "windows"))]
    pub fn invalidate_mmap(&mut self, budget: &ContentCacheBudget) {
        if self.content.clear() {
            budget.release(self.size);
        }
    }

    #[cfg(target_os = "windows")]
    pub fn invalidate_mmap(&mut self, _: &ContentCacheBudget) {}

    pub fn update_metadata(
        &mut self,
        budget: &ContentCacheBudget,
        modified_secs: Option<u64>,
        new_size: Option<u64>,
    ) {
        if let Some(modified) = modified_secs
            && self.modified < modified
        {
            self.modified = modified;
        }

        self.invalidate_mmap(budget);

        if let Some(size) = new_size {
            self.size = size;
        }
    }

    /// Get the cached file contents or lazily load and cache them.
    ///
    /// Returns `None` if the file is too large, empty, can't be opened, **or
    /// the cache budget is exhausted**. Callers that need content regardless
    /// of the budget should use [`get_content_for_search`].
    ///
    /// On Windows we never back this cache — `memmap2` would require a full
    /// `std::fs::read` heap copy and the OS page cache already absorbs repeat
    /// reopens. Returning `None` keeps callers on the scratch-read slow path
    /// and avoids duplicating every indexed file on the heap.
    #[cfg(target_os = "windows")]
    pub(crate) fn get_cached_content(
        &self,
        _arena: ArenaPtr,
        _base_path: &Path,
        _budget: &ContentCacheBudget,
    ) -> Option<&[u8]> {
        None
    }

    #[cfg(not(target_os = "windows"))]
    pub(crate) fn get_cached_content(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        budget: &ContentCacheBudget,
    ) -> Option<cache::Cached> {
        if let Some(content) = self.content.get() {
            return Some(content);
        }

        if self.size < MMAP_THRESHOLD || self.size > budget.max_file_size {
            return None;
        }

        if !budget.reserve(self.size) {
            return None;
        }

        // The watcher invalidates changed mappings. A concurrent truncate can still cause SIGBUS.
        let mapped = std::fs::File::open(self.absolute_path(arena, base_path))
            .and_then(|file| unsafe { memmap2::Mmap::map(&file) });
        if !mapped.is_ok_and(|map| map.len() as u64 == self.size && self.content.install(map)) {
            budget.release(self.size);
        }
        self.content.get()
    }

    // Uncached files remain searchable after the persistent cache budget fills.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn get_content_for_search<'a>(
        &'a self,
        buf: &'a mut Vec<u8>,
        #[cfg_attr(target_os = "windows", allow(unused_variables))] mmap_slot: &'a mut SearchMaps,
        arena: ArenaPtr,
        base_path: &Path,
        budget: &ContentCacheBudget,
        base_dir: Option<&std::fs::File>,
        max_file_size: u64,
        follow_symlinks: bool,
    ) -> Option<&'a [u8]> {
        let limit = budget.max_file_size.min(max_file_size);
        if self.is_binary() {
            return None;
        }
        if self.size_needs_stat() {
            self.read_current_file(arena, base_path, base_dir, follow_symlinks, limit, buf)?;
            return (!detect_binary_content(buf)).then_some(buf.as_slice());
        }

        if self.size == 0 || self.size > limit {
            return None;
        }

        #[cfg(not(target_os = "windows"))]
        {
            if let Some(cached) = self.get_cached_content(arena, base_path, budget) {
                return Some(mmap_slot.cached.insert(cached));
            }
        }

        let mut file = self.open_for_search(arena, base_path, base_dir)?;

        #[cfg(not(target_os = "windows"))]
        if self.size >= FRESH_MMAP_THRESHOLD {
            let mmap = unsafe { memmap2::Mmap::map(&file) }.ok()?;
            let stored = mmap_slot.fresh.insert(mmap);
            return Some(stored);
        } else {
            let _ = (mmap_slot, arena);
        }

        let len = self.size as usize;
        buf.resize(len, 0);

        file.read_exact(buf).ok()?;
        Some(buf)
    }

    pub(crate) fn read_current_file(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        base_dir: Option<&std::fs::File>,
        follow_symlinks: bool,
        limit: u64,
        buf: &mut Vec<u8>,
    ) -> Option<()> {
        let file = if follow_symlinks {
            self.open_for_search(arena, base_path, base_dir)?
        } else {
            self.open_without_symlinks(arena, base_path, base_dir)?
        };
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > limit {
            return None;
        }
        buf.clear();
        file.take(limit.saturating_add(1)).read_to_end(buf).ok()?;
        (buf.len() as u64 <= limit).then_some(())
    }

    fn open_for_search(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        #[cfg_attr(not(unix), allow(unused_variables))] base_dir: Option<&std::fs::File>,
    ) -> Option<std::fs::File> {
        let mut path_buf = [0u8; PATH_BUF_SIZE];
        #[cfg(unix)]
        if let Some(dir) = base_dir
            && self.relative_path_len() < path_buf.len()
        {
            let path = self.write_relative_cstr(arena, &mut path_buf);
            return open_file_at(dir, path, 0);
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        options
            .open(self.write_absolute_path(arena, base_path, &mut path_buf))
            .ok()
    }

    #[cfg(unix)]
    fn open_without_symlinks(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        base_dir: Option<&std::fs::File>,
    ) -> Option<std::fs::File> {
        let mut buf = [0; PATH_BUF_SIZE];
        let len = self.write_relative_cstr(arena, &mut buf).to_bytes().len();
        let root;
        let root = match base_dir {
            Some(dir) => dir,
            None => {
                use std::os::unix::fs::OpenOptionsExt;
                root = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | DIRECTORY_SEARCH)
                    .open(base_path)
                    .ok()?;
                &root
            }
        };
        let mut parent = None;
        let mut start = 0;
        while let Some(next) = memchr::memchr(b'/', &buf[start..len]) {
            let end = start + next;
            buf[end] = 0;
            let component = std::ffi::CStr::from_bytes_with_nul(&buf[start..=end]).ok()?;
            parent = Some(open_file_at(
                parent.as_ref().unwrap_or(root),
                component,
                libc::O_DIRECTORY | libc::O_NOFOLLOW | DIRECTORY_SEARCH,
            )?);
            start = end + 1;
        }
        let filename = std::ffi::CStr::from_bytes_with_nul(&buf[start..=len]).ok()?;
        open_file_at(parent.as_ref().unwrap_or(root), filename, libc::O_NOFOLLOW)
    }

    #[cfg(windows)]
    fn open_without_symlinks(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        _: Option<&std::fs::File>,
    ) -> Option<std::fs::File> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_SHARE_READ: u32 = 1;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let mut buf = [0; PATH_BUF_SIZE];
        let relative = self.path.read_to_buf(arena, &mut buf);
        let mut components = relative.split('/').peekable();
        let mut path = std::fs::canonicalize(base_path).ok()?;
        let mut parents = smallvec::SmallVec::<[std::fs::File; 8]>::new();
        while let Some(component) = components.next() {
            if component.contains(':') || component.ends_with(['.', ' ']) {
                return None;
            }
            path.push(component);
            let mut options = std::fs::OpenOptions::new();
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            let is_parent = components.peek().is_some();
            if is_parent {
                // Hold each directory open without write or delete sharing during descent.
                options
                    .access_mode(FILE_READ_ATTRIBUTES)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
            } else {
                options.read(true);
            }
            let file = options.open(&path).ok()?;
            if file.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
            if !is_parent {
                return Some(file);
            }
            parents.push(file);
        }
        None
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const DIRECTORY_SEARCH: libc::c_int = libc::O_PATH;
#[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "netbsd"))]
const DIRECTORY_SEARCH: libc::c_int = libc::O_SEARCH;
#[cfg(all(
    unix,
    not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
const DIRECTORY_SEARCH: libc::c_int = 0;

#[cfg(unix)]
fn open_file_at(
    dir: &std::fs::File,
    path: &std::ffi::CStr,
    flags: libc::c_int,
) -> Option<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    loop {
        // The directory FD stays borrowed. A successful openat returns an owned FD.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                path.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | flags,
            )
        };
        if fd >= 0 {
            return Some(unsafe { std::fs::File::from_raw_fd(fd) });
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}

/// Per-thread scratch slot owning a transient mmap returned from
/// [`FileItem::get_content_for_search`]. `Option<Mmap>` on Unix,
/// unit on Windows where mmap is unused.
#[cfg(not(target_os = "windows"))]
pub type MmapSlot = Option<memmap2::Mmap>;
#[cfg(target_os = "windows")]
pub type MmapSlot = ();

#[cfg(not(target_os = "windows"))]
#[derive(Default)]
pub(crate) struct SearchMaps {
    fresh: MmapSlot,
    cached: Option<cache::Cached>,
}

#[cfg(target_os = "windows")]
pub(crate) type SearchMaps = ();

impl Constrainable for FileItem {
    #[inline]
    fn has_extension(&self, arena: ArenaPtr, extension: &str, _scratch: &mut String) -> bool {
        self.path.has_extension(arena, extension)
    }

    #[inline]
    fn write_file_name(&self, arena: ArenaPtr, out: &mut String) {
        self.path.write_filename_to(arena, out);
    }

    #[inline]
    fn write_relative_path(&self, arena: ArenaPtr, out: &mut String) {
        self.path.write_to_string(arena, out);
    }

    #[inline]
    fn git_status(&self) -> Option<crate::git::Status> {
        self.git_status
    }

    #[inline]
    fn layer_id(&self) -> LayerId {
        FileItem::layer_id(self)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Score {
    pub total: i32,
    pub base_score: i32,
    pub filename_bonus: i32,
    pub special_filename_bonus: i32,
    pub frecency_boost: i32,
    pub git_status_boost: i32,
    pub git_recency_boost: i32,
    pub distance_penalty: i32,
    pub current_file_penalty: i32,
    pub combo_match_boost: i32,
    pub path_alignment_bonus: i32,
    pub exact_match: bool,
    pub match_type: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct PaginationArgs {
    pub offset: usize,
    pub limit: usize,
}

impl Default for PaginationArgs {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 100,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScoringContext<'a> {
    pub query: &'a FFFQuery<'a>,
    pub project_path: Option<&'a Path>,
    pub current_file: Option<&'a str>,
    pub max_typos: u16,
    pub max_threads: usize,
    pub last_same_query_match: Option<QueryMatchEntry>,
    pub combo_boost_score_multiplier: i32,
    pub min_combo_count: u32,
    pub pagination: PaginationArgs,
}

impl ScoringContext<'_> {
    pub fn effective_query(&self) -> &str {
        match &self.query.fuzzy_query {
            FuzzyQuery::Text(t) => t,
            FuzzyQuery::Parts(parts) if !parts.is_empty() => parts[0],
            _ => self.query.raw_query.trim(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchResult<'a> {
    pub items: Vec<&'a FileItem>,
    pub scores: Vec<Score>,
    pub match_byte_offsets: Vec<smallvec::SmallVec<[(u32, u32); 4]>>,
    pub total_matched: usize,
    pub total_files: usize,
    pub location: Option<Location>,
}

/// Search result for directory-only fuzzy search.
#[derive(Debug, Clone, Default)]
pub struct DirSearchResult<'a> {
    pub items: Vec<&'a DirItem>,
    pub scores: Vec<Score>,
    pub total_matched: usize,
    pub total_dirs: usize,
}

/// A single item in a mixed (files + directories) search result.
#[derive(Debug, Clone)]
pub enum MixedItemRef<'a> {
    File(&'a FileItem),
    Dir(&'a DirItem),
}

/// Search result for mixed (files + directories) fuzzy search.
/// Items are interleaved by total score in descending order.
#[derive(Debug, Clone, Default)]
pub struct MixedSearchResult<'a> {
    pub items: Vec<MixedItemRef<'a>>,
    pub scores: Vec<Score>,
    pub total_matched: usize,
    pub total_files: usize,
    pub total_dirs: usize,
    pub location: Option<Location>,
}

impl Default for MixedItemRef<'_> {
    fn default() -> Self {
        // Should never be used, exists only for Default derive on MixedSearchResult
        unreachable!("MixedItemRef::default should not be called")
    }
}

#[derive(Debug)]
pub struct ContentCacheBudget {
    pub max_files: usize,
    pub max_bytes: u64,
    pub max_file_size: u64,
    pub cached_count: AtomicUsize,
    pub cached_bytes: AtomicU64,
}

impl ContentCacheBudget {
    pub fn unlimited() -> Self {
        Self {
            max_files: usize::MAX,
            max_bytes: u64::MAX,
            max_file_size: MAX_FFFILE_SIZE,
            cached_count: AtomicUsize::new(0),
            cached_bytes: AtomicU64::new(0),
        }
    }

    pub fn zero() -> Self {
        Self {
            max_files: 0,
            max_bytes: 0,
            max_file_size: 0,
            cached_count: AtomicUsize::new(0),
            cached_bytes: AtomicU64::new(0),
        }
    }

    // Byte budget
    pub fn is_exhausted(&self) -> bool {
        self.cached_count.load(Ordering::Relaxed) >= self.max_files
            || self.cached_bytes.load(Ordering::Relaxed) >= self.max_bytes
    }

    pub fn new_for_repo(file_count: usize) -> Self {
        let max_files = if file_count > 50_000 {
            5_000
        } else if file_count > 10_000 {
            10_000
        } else {
            30_000 // effectively unlimited for small repos
        };

        let max_bytes = if file_count > 50_000 {
            128 * 1024 * 1024 // 128 MB
        } else if file_count > 10_000 {
            256 * 1024 * 1024 // 256 MB
        } else {
            MAX_CACHED_CONTENT_BYTES // 512 MB
        };

        Self {
            max_files,
            max_bytes,
            max_file_size: MAX_FFFILE_SIZE,
            cached_count: AtomicUsize::new(0),
            cached_bytes: AtomicU64::new(0),
        }
    }

    /// Apply an explicit file cap verbatim, keeping the default byte caps.
    /// `0` means no persistent caching at all — files stay searchable through
    /// the temporary mmaps that grep releases after each call.
    pub fn with_max_files(max_files: usize) -> Self {
        Self {
            max_files,
            ..Self::default()
        }
    }

    /// Build a budget from caller-supplied overrides.
    ///
    /// Each argument is a cap; `0` means "use the library default for that
    /// cap" (inherits from [`Self::default`], which is `new_for_repo(30_000)`).
    /// Returns `None` when every cap is `0`, signalling to the picker that it
    /// should auto-size the budget from the final scanned file count rather
    /// than applying an explicit override.
    pub fn from_overrides(max_files: usize, max_bytes: u64, max_file_size: u64) -> Option<Self> {
        if max_files == 0 && max_bytes == 0 && max_file_size == 0 {
            return None;
        }

        let mut budget = Self::default();
        if max_files > 0 {
            budget.max_files = max_files;
        }
        if max_bytes > 0 {
            budget.max_bytes = max_bytes;
        }
        if max_file_size > 0 {
            budget.max_file_size = max_file_size;
        }
        Some(budget)
    }

    pub fn reset(&self) {
        self.cached_count.store(0, Ordering::Relaxed);
        self.cached_bytes.store(0, Ordering::Relaxed);
    }

    #[cfg(not(target_os = "windows"))]
    #[allow(deprecated, reason = "Atomic::try_update requires Rust 1.95")]
    fn reserve(&self, size: u64) -> bool {
        let Some(limit) = self.max_bytes.checked_sub(size) else {
            return false;
        };
        if self.cached_bytes.load(Ordering::Relaxed) > limit {
            return false;
        }
        let count = self
            .cached_count
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.max_files).then(|| n + 1)
            });
        if count.is_err() {
            return false;
        }
        let bytes = self
            .cached_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n <= limit).then(|| n + size)
            });
        if bytes.is_err() {
            self.cached_count.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    #[cfg(not(target_os = "windows"))]
    fn release(&self, size: u64) {
        self.cached_bytes.fetch_sub(size, Ordering::Relaxed);
        self.cached_count.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Default for ContentCacheBudget {
    fn default() -> Self {
        Self::new_for_repo(30_000)
    }
}

#[cfg(test)]
mod content_cache_budget_tests {
    use super::*;

    #[test]
    fn file_item_fits_48_bytes() {
        #[cfg(all(target_pointer_width = "64", not(windows)))]
        assert_eq!(size_of::<FileItem>(), 48);
        assert!(size_of::<FileItem>() <= 48);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cloned_files_do_not_share_cached_maps() {
        let mut f = FileItem::new_raw(0, 0, 0, None, false);
        let map = memmap2::MmapMut::map_anon(8192)
            .unwrap()
            .make_read_only()
            .unwrap();
        assert!(f.content.install(map));
        assert!(f.clone().content.get().is_none());
        let held = f.content.get().unwrap();
        assert!(f.content.clear());
        assert!(f.content.get().is_none());
        assert_eq!(held.len(), 8192);
    }

    #[test]
    fn absolute_paths_preserve_the_complete_os_path_across_the_stack_limit() {
        let relative = "é.rs";
        let mut file = FileItem::new_raw(0, 0, 0, None, false);
        let (store, paths) = crate::simd_path::build_chunked_path_store_from_strings(
            &[relative.to_string()],
            std::slice::from_ref(&file),
        );
        file.set_path(paths.into_iter().next().unwrap());
        let mut buf = [0; PATH_BUF_SIZE];
        let arena = store.as_arena_ptr();
        let short = file.write_absolute_path(arena, Path::new("a"), &mut buf);
        assert!(matches!(short, Cow::Borrowed(_)));
        assert_eq!(short.as_ref(), Path::new("a").join(relative));
        for n in [PATH_BUF_SIZE - 2, PATH_BUF_SIZE + 1] {
            let base = PathBuf::from("x".repeat(n));
            let absolute = file.write_absolute_path(arena, &base, &mut buf);
            assert_eq!(absolute.as_ref(), base.join(relative));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let base = Path::new(OsStr::from_bytes(b"dir/\xff"));
            let absolute = file.write_absolute_path(arena, base, &mut buf);
            assert_eq!(absolute.as_ref(), base.join(relative));
        }
    }

    #[cfg(unix)]
    #[test]
    fn parallel_cache_fill_and_invalidation_count_once() {
        let root = tempfile::tempdir().unwrap();
        let budget = ContentCacheBudget::default();
        let path = "cached.txt";
        let bytes = vec![42; MMAP_THRESHOLD as usize + 1];
        std::fs::write(root.path().join(path), &bytes).unwrap();
        let mut file = FileItem::new_raw(0, bytes.len() as u64, 0, None, false);
        let (store, paths) = crate::simd_path::build_chunked_path_store_from_strings(
            &[path.into()],
            std::slice::from_ref(&file),
        );
        file.set_path(paths.into_iter().next().unwrap());
        for _ in 0..2 {
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        let contents = file
                            .get_cached_content(store.as_arena_ptr(), root.path(), &budget)
                            .unwrap();
                        assert_eq!(&contents[..], bytes.as_slice());
                    });
                }
            });
            assert_eq!(budget.cached_count.load(Ordering::Relaxed), 1);
            assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), file.size);
            file.invalidate_mmap(&budget);
            assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
            assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn parallel_cache_fills_respect_file_and_byte_limits() {
        let root = tempfile::tempdir().unwrap();
        let size = MMAP_THRESHOLD;
        let names: Vec<_> = (0..16).map(|i| format!("{i}.txt")).collect();
        let mut files = vec![FileItem::new_raw(0, size, 0, None, false); names.len()];
        let (store, paths) =
            crate::simd_path::build_chunked_path_store_from_strings(&names, &files);
        for ((file, path), name) in files.iter_mut().zip(paths).zip(names) {
            file.set_path(path);
            std::fs::File::create(root.path().join(name))
                .unwrap()
                .set_len(size)
                .unwrap();
        }

        for budget in [
            ContentCacheBudget::with_max_files(2),
            ContentCacheBudget::from_overrides(0, 2 * size, 0).unwrap(),
        ] {
            let barrier = std::sync::Barrier::new(files.len());
            std::thread::scope(|scope| {
                for file in &files {
                    scope.spawn(|| {
                        barrier.wait();
                        file.get_cached_content(store.as_arena_ptr(), root.path(), &budget);
                    });
                }
            });
            assert_eq!(budget.cached_count.load(Ordering::Relaxed), 2);
            assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 2 * size);
            for file in &mut files {
                file.invalidate_mmap(&budget);
            }
            assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
            assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_or_stale_mapping_releases_capacity() {
        let root = tempfile::tempdir().unwrap();
        let budget = ContentCacheBudget::with_max_files(1);
        let size = MMAP_THRESHOLD;
        let mut file = FileItem::new_raw(0, size, 0, None, false);
        let (store, paths) = crate::simd_path::build_chunked_path_store_from_strings(
            &["file.txt".into()],
            std::slice::from_ref(&file),
        );
        file.set_path(paths.into_iter().next().unwrap());
        let arena = store.as_arena_ptr();
        assert!(
            file.get_cached_content(arena, root.path(), &budget)
                .is_none()
        );
        let on_disk = std::fs::File::create(root.path().join("file.txt")).unwrap();
        on_disk.set_len(size + 1).unwrap();
        assert!(
            file.get_cached_content(arena, root.path(), &budget)
                .is_none()
        );
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
        file.update_metadata(&budget, None, Some(size + 1));
        assert!(
            file.get_cached_content(arena, root.path(), &budget)
                .is_some()
        );
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 1);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), size + 1);
        file.update_metadata(&budget, None, Some(size));
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
    }

    #[cfg(unix)]
    #[test]
    fn uncached_search_reads_relative_and_absolute_paths() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        let path = "nested/é file.txt";
        let directory = std::fs::File::open(root.path()).unwrap();
        let budget = ContentCacheBudget::with_max_files(0);
        for size in [17, FRESH_MMAP_THRESHOLD as usize + 17] {
            let contents = vec![b'x'; size];
            std::fs::write(root.path().join(path), &contents).unwrap();
            let mut file = FileItem::new_raw(7, size as u64, 0, None, false);
            let (store, strings) = crate::simd_path::build_chunked_path_store_from_strings(
                &[path.to_string()],
                std::slice::from_ref(&file),
            );
            file.set_path(strings.into_iter().next().unwrap());
            for base_dir in [Some(&directory), None] {
                let mut buf = Vec::new();
                let mut mmap = SearchMaps::default();
                let actual = file
                    .get_content_for_search(
                        &mut buf,
                        &mut mmap,
                        store.as_arena_ptr(),
                        root.path(),
                        &budget,
                        base_dir,
                        budget.max_file_size,
                        false,
                    )
                    .unwrap();
                assert_eq!(actual, contents);
                assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
            }
        }
    }

    #[test]
    fn with_max_files_applies_the_cap_verbatim() {
        // regression: the cap used to be routed through new_for_repo, which
        // read it as a repo file count and bucketed 2000 up to 30_000
        assert_eq!(ContentCacheBudget::with_max_files(2000).max_files, 2000);
        assert_eq!(ContentCacheBudget::with_max_files(7).max_files, 7);
        assert_eq!(
            ContentCacheBudget::with_max_files(1_000_000).max_files,
            1_000_000
        );
    }

    #[test]
    fn with_max_files_zero_disables_persistent_caching_but_keeps_grep() {
        let budget = ContentCacheBudget::with_max_files(0);
        assert_eq!(budget.max_files, 0);
        assert!(budget.is_exhausted());
        // temporary-mmap grep is gated on max_file_size, which must survive
        assert_eq!(budget.max_file_size, MAX_FFFILE_SIZE);
        assert!(budget.max_bytes > 0);
    }

    #[test]
    fn with_max_files_keeps_default_byte_caps() {
        let budget = ContentCacheBudget::with_max_files(2000);
        let default = ContentCacheBudget::default();
        assert_eq!(budget.max_bytes, default.max_bytes);
        assert_eq!(budget.max_file_size, default.max_file_size);
    }
}

#[cfg(test)]
mod detect_binary_tests {
    use super::*;

    fn classify(content: &[u8]) -> bool {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("f");
        std::fs::write(&path, content).unwrap();
        let (item, _) = FileItem::new(path.clone(), root.path(), None);
        item.detect_binary_per_byte(&path, &mut [0u8; BINARY_CLASSIFICATION_CHUNK_SIZE]);
        item.is_binary()
    }

    #[test]
    fn detects_nul_in_small_file() {
        let mut content = vec![b'a'; BINARY_CLASSIFICATION_CHUNK_SIZE * 3];
        content[10] = 0;
        assert!(classify(&content));
        assert!(!classify(b"plain text\n"));
    }

    #[test]
    fn reads_only_first_max_size_bytes() {
        let mut content = vec![b'a'; MAX_FFFILE_SIZE as usize + 1];
        content[0] = 0;
        assert!(classify(&content));

        content[0] = b'a';
        content[MAX_FFFILE_SIZE as usize] = 0;
        assert!(!classify(&content));
    }
}

#[cfg(test)]
mod definition_flag_tests {
    use super::FileItem;

    #[test]
    fn language_and_existing_flags_preserve_each_other() {
        for binary in [false, true] {
            for deleted in [false, true] {
                for layer in 0..crate::MAX_INDEX_LAYERS as u8 {
                    let mut file = FileItem::new_raw(0, 0, 0, None, binary);
                    file.set_deleted(deleted);
                    file.set_size_needs_stat(true);
                    file.set_layer(layer);
                    assert!(!file.supports_definitions());
                    for filename in ["file.rs", "file.py", "file.txt", "file.ml", "file.rs"] {
                        file.mark_definition_language(filename);
                        assert_eq!(file.is_binary(), binary);
                        assert_eq!(file.is_deleted(), deleted);
                        assert_eq!(file.layer_id(), layer);
                        assert!(file.size_needs_stat());
                        assert_eq!(file.supports_definitions(), filename != "file.txt");
                    }

                    assert_eq!(file.is_overflow(), layer != 0);
                    let mut clone = file.clone();
                    assert_eq!(clone.is_binary(), binary);
                    assert_eq!(clone.is_deleted(), deleted);
                    assert_eq!(clone.layer_id(), layer);
                    assert!(clone.supports_definitions());
                    clone.set_binary(!binary);
                    clone.set_deleted(!deleted);
                    clone.set_layer((layer + 1) % crate::MAX_INDEX_LAYERS as u8);
                    assert!(clone.supports_definitions());
                    clone.set_binary(false);
                    clone.set_deleted(false);
                    clone.set_layer(0);
                    assert!(!clone.is_overflow());
                    assert!(clone.is_definition_match("fn needle() {}", &[(3, 9)]));
                    assert_eq!(file.is_binary(), binary);
                    assert_eq!(file.is_deleted(), deleted);
                    assert_eq!(file.layer_id(), layer);
                }
            }
        }
    }
}
