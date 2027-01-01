#[cfg(not(windows))]
use crate::constants::FRESH_MMAP_THRESHOLD;
use crate::grep::GrepMatch;
#[cfg(unix)]
use crate::grep::{CachedLines, LiteralFilter};
use crate::index::handle::ArenaPtr;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "windows"))]
mod cache;
#[cfg(unix)]
pub(crate) use cache::Stamp;
pub(crate) mod file_io;
use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering};

#[cfg(all(test, not(target_os = "windows")))]
use crate::constants::MMAP_THRESHOLD;
use crate::constants::{MAX_CACHED_CONTENT_BYTES, MAX_FFFILE_SIZE, PATH_BUF_SIZE};
use crate::index::constraints::Constrainable;
use crate::index::layers::{LAYER_MASK, LAYER_SHIFT, LayerId};
use crate::query_tracker::QueryMatchEntry;
use crate::simd_path::ArenaView;
use fff_query_parser::{FFFQuery, FuzzyQuery, Location};

/// Storage for file and directory paths. Explicit arena handles are valid until their index is dropped or replaced.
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

    // Ordinary path reads borrow the picker directly, bypassing handle registration.
    #[doc(hidden)]
    fn with_file_arena<R>(&self, file: &FileItem, f: impl FnOnce(ArenaView<'_>) -> R) -> R
    where
        Self: Sized,
    {
        self.arena_for(file).read(&file.path, f)
    }

    #[doc(hidden)]
    fn with_dir_arena<R>(&self, dir: &DirItem, f: impl FnOnce(ArenaView<'_>) -> R) -> R
    where
        Self: Sized,
    {
        self.arena_for_dir(dir).read(&dir.path, f)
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

    pub(crate) fn read_relative_path<'a>(&self, arena: ArenaView, buf: &'a mut [u8]) -> &'a str {
        self.path.read_to_buf(arena, buf)
    }

    /// Relative dir path as owned String (cold path).
    pub fn relative_path(&self, arena: impl FFFStringStorage) -> String {
        arena.with_dir_arena(self, |view| self.relative_path_in(view))
    }

    pub(crate) fn relative_path_in(&self, arena: ArenaView) -> String {
        let mut out = String::new();
        if !arena.is_null() {
            self.path.write_to_string(arena, &mut out);
        }
        out
    }

    /// Write the last segment (dirname) of this directory path to `out`.
    pub fn write_dir_name(&self, arena: ArenaPtr, out: &mut String) {
        arena.read(&self.path, |view| self.write_dir_name_in(view, out));
    }

    pub(crate) fn write_dir_name_in(&self, arena: ArenaView, out: &mut String) {
        out.clear();
        let total = self.path.byte_len as usize;
        let offset = self.last_segment_offset as usize;
        if offset >= total || arena.is_null() {
            return;
        }
        // Read the full path, then slice from last_segment_offset
        let mut buf = [0u8; PATH_BUF_SIZE];
        let full = self.path.read_to_buf(arena, &mut buf);
        out.push_str(full.get(offset..).unwrap_or_default());
    }

    /// The dirname (last segment) as an owned String. Cold path.
    pub fn dir_name(&self, arena: impl FFFStringStorage) -> String {
        let mut out = String::new();
        arena.with_dir_arena(self, |view| self.write_dir_name_in(view, &mut out));
        out
    }

    /// A path = base_path + "/" + relative. Cold path, allocates.
    pub fn absolute_path(&self, arena: impl FFFStringStorage, base_path: &Path) -> PathBuf {
        arena.with_dir_arena(self, |view| {
            if view.is_null() {
                return PathBuf::new();
            }
            let rel = self.relative_path_in(view);
            if rel.is_empty() {
                base_path.to_path_buf()
            } else {
                base_path.join(&rel)
            }
        })
    }
}

impl Constrainable for DirItem {
    #[inline]
    fn write_file_name(&self, arena: ArenaView, out: &mut String) {
        // For dirs, the "file name" equivalent is the last path segment
        self.write_dir_name_in(arena, out);
    }

    #[inline]
    fn append_relative_path(&self, arena: ArenaView, out: &mut Vec<u8>) {
        self.path.append_bytes(arena, out);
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
    // Bits 0–1 mark a deferred stat and a watcher edit, 2–3 select the layer, 4–7 the language.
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
        arena.with_file_arena(self, |view| self.absolute_path_in(view, base_path))
    }

    fn absolute_path_in(&self, arena: ArenaView, base_path: &Path) -> PathBuf {
        let mut buf = [0u8; PATH_BUF_SIZE];
        if arena.is_null() {
            return PathBuf::new();
        }
        let rel = self.path.read_to_buf(arena, &mut buf);
        base_path.join(rel)
    }

    pub(crate) fn prepare_for_restore(&mut self, arena: ArenaView, scratch: &mut Vec<u8>) {
        // Content may differ between worktrees. Grep checks the current bytes on demand.
        self.state &= !Self::EDITED;
        self.set_size_needs_stat(true);
        if self.is_binary() {
            let name = self.path.filename_str(arena, scratch);
            self.set_binary(crate::file_picker::binary_extension_hint(name));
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
        arena.with_file_arena(self, |view| self.dir_str_in(view))
    }

    pub(crate) fn dir_str_in(&self, arena: ArenaView) -> String {
        let mut s = String::with_capacity(64);
        if !arena.is_null() {
            self.path.write_dir_to(arena, &mut s);
        }
        s
    }

    pub fn file_name(&self, arena: impl FFFStringStorage) -> String {
        arena.with_file_arena(self, |view| self.file_name_in(view))
    }

    fn file_name_in(&self, arena: ArenaView) -> String {
        let mut s = String::with_capacity(32);
        if !arena.is_null() {
            self.path.write_filename_to(arena, &mut s);
        }
        s
    }

    pub fn relative_path(&self, arena: impl FFFStringStorage) -> String {
        arena.with_file_arena(self, |view| self.relative_path_in(view))
    }

    pub(crate) fn relative_path_in(&self, arena: ArenaView) -> String {
        let mut s = String::with_capacity(64);
        if !arena.is_null() {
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

    pub(crate) fn relative_path_eq(&self, arena: ArenaView, other: &str) -> bool {
        self.path.equals(arena, other)
    }

    pub(crate) fn relative_path_starts_with(&self, arena: ArenaView, prefix: &str) -> bool {
        let mut buf = [0u8; PATH_BUF_SIZE];
        let path = self.path.read_to_buf(arena, &mut buf);
        path.starts_with(prefix)
    }

    #[inline]
    pub fn total_frecency_score(&self) -> i32 {
        self.access_frecency_score as i32 + self.modification_frecency_score as i32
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

    pub(crate) fn detect_binary_per_byte(&self, path: &Path, chunk: &mut [u8]) {
        if !self.is_binary()
            && self.size != 0
            && let Ok(file) = file_io::open_read_only(path)
            && file_io::is_binary(file, chunk, None)
        {
            self.set_binary(true);
        }
    }

    pub(crate) fn mark_edited(&mut self) {
        self.state |= Self::EDITED;
    }

    pub(crate) fn mark_scanned_binary(&self) {
        if self.state & Self::EDITED == 0 && !self.is_deleted() {
            self.set_binary(true);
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
    const EDITED: u8 = 2;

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
    /// Discard cached contents after a file change. Existing readers keep their snapshot.
    #[cfg(not(target_os = "windows"))]
    pub fn invalidate_mmap(&mut self, budget: &ContentCacheBudget) {
        if let Some(bytes) = self.content.clear() {
            budget.release(bytes);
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

    #[cfg(not(windows))]
    pub(crate) fn cache_bytes(
        &self,
        budget: &ContentCacheBudget,
        stamp: Option<cache::Stamp>,
        bytes: impl FnOnce() -> Box<[u8]>,
    ) {
        if budget.try_reserve(self.size) && !self.content.install(stamp, bytes) {
            budget.release(self.size);
        }
    }

    #[cfg(unix)]
    fn discard_cached(&self, budget: &ContentCacheBudget, entry: &cache::Cached) {
        if let Some(size) = self.content.discard(entry) {
            budget.release(size);
        }
    }

    #[cfg(unix)]
    pub(crate) fn cache_lines(
        &self,
        budget: &ContentCacheBudget,
        stamp: Stamp,
        lines: CachedLines,
    ) {
        if let Some(entry) = self.content.get()
            && entry.stamp == Some(stamp)
            && let cache::Storage::Lines(old) = &entry.bytes
            && old.has_context()
        {
            if old.remember_scan_miss(&lines) {
                return;
            }
            self.discard_cached(budget, &entry);
        }
        let size = lines.bytes().len() as u64;
        if budget.try_reserve(size) && !self.content.install_lines(stamp, lines) {
            budget.release(size);
        }
    }

    #[cfg(all(test, not(target_os = "windows")))]
    pub(crate) fn get_cached_content(
        &self,
        arena: ArenaView,
        base_path: &Path,
        budget: &ContentCacheBudget,
    ) -> Option<cache::Cached> {
        SearchFiles::new(base_path, budget, 1, budget.max_file_size, false, true)
            .read(self, arena)?;
        self.content.get()
    }
}

/// Legacy slot type retained for Rust clients.
#[cfg(not(target_os = "windows"))]
pub type MmapSlot = Option<memmap2::Mmap>;
#[cfg(target_os = "windows")]
pub type MmapSlot = ();

pub(crate) struct SearchFiles<'a> {
    base_path: &'a Path,
    base_dir: Option<std::fs::File>,
    follow_symlinks: bool,
    limit: u64,
    #[cfg(not(windows))]
    budget: &'a ContentCacheBudget,
    #[cfg(not(windows))]
    cache_limit: u64,
    #[cfg(not(windows))]
    watched: bool,
}

pub(crate) struct FileReader<'a> {
    files: &'a SearchFiles<'a>,
    bytes: Vec<u8>,
    // Whole-file reads can move their buffer into the cache. Keep the scan window initialized.
    #[cfg(unix)]
    window: Vec<u8>,
    path: [u8; PATH_BUF_SIZE],
    #[cfg(target_os = "linux")]
    parent: Option<(Box<[u8]>, std::fs::File)>,
    #[cfg(not(windows))]
    required_byte: u8,
}

impl<'a> SearchFiles<'a> {
    pub(crate) fn new(
        base_path: &'a Path,
        budget: &'a ContentCacheBudget,
        #[cfg_attr(windows, allow(unused_variables))] file_count: usize,
        max_file_size: u64,
        follow_symlinks: bool,
        #[cfg_attr(windows, allow(unused_variables))] watched: bool,
    ) -> Self {
        let limit = budget.max_file_size.min(max_file_size);
        Self {
            base_path,
            #[cfg(unix)]
            base_dir: std::fs::File::open(base_path).ok(),
            #[cfg(not(unix))]
            base_dir: None,
            follow_symlinks,
            limit,
            #[cfg(not(windows))]
            budget,
            // Prefer files that fit an equal share of this search's cache budget.
            #[cfg(not(windows))]
            cache_limit: budget.max_bytes / file_count.min(budget.max_files).max(1) as u64,
            #[cfg(not(windows))]
            watched,
        }
    }

    pub(crate) fn reader(
        &self,
        #[cfg_attr(windows, allow(unused_variables))] required_byte: u8,
    ) -> FileReader<'_> {
        FileReader {
            files: self,
            bytes: Vec::new(),
            #[cfg(unix)]
            window: Vec::new(),
            path: [0; PATH_BUF_SIZE],
            #[cfg(target_os = "linux")]
            parent: None,
            #[cfg(not(windows))]
            required_byte,
        }
    }

    #[cfg(all(test, not(windows)))]
    fn read(&self, item: &FileItem, arena: ArenaView) -> Option<Vec<u8>> {
        let mut result = None;
        self.reader(0).search(
            item,
            arena,
            #[cfg(unix)]
            None,
            |bytes| {
                result = Some(bytes.to_vec());
                Vec::new()
            },
        )?;
        result
    }

    fn read_current<'b>(
        &self,
        item: &FileItem,
        arena: ArenaView,
        buf: &'b mut Vec<u8>,
    ) -> Option<&'b [u8]> {
        let bytes = item.path.read_current_file(
            arena,
            self.base_path,
            self.base_dir.as_ref(),
            self.follow_symlinks,
            self.limit,
            buf,
        )?;
        (!detect_binary_content(bytes)).then_some(bytes)
    }
}

impl FileReader<'_> {
    #[cfg(not(windows))]
    fn is_current(&mut self, item: &FileItem, arena: ArenaView, stamp: &cache::Stamp) -> bool {
        let files = self.files;
        #[cfg(target_os = "linux")]
        if let Some(dir) = &files.base_dir
            && let Some(path) = item.path.write_relative_cstr(arena, &mut self.path)
        {
            use rustix::io::Errno;
            let stat = if files.follow_symlinks {
                rustix::fs::statat(dir, path, rustix::fs::AtFlags::empty())
            } else {
                file_io::stat_without_symlinks(dir, path, &mut self.parent)
            };
            match stat {
                Ok(stat) => {
                    return stat.st_size as u64 == item.size
                        && cache::Stamp::from_stat(&stat) == *stamp;
                }
                Err(Errno::NOSYS | Errno::INVAL | Errno::PERM) => {}
                Err(_) => return false,
            }
        }
        if !files.follow_symlinks {
            return item
                .path
                .open_for_search(
                    arena,
                    files.base_path,
                    files.base_dir.as_ref(),
                    false,
                    &mut self.path,
                )
                .and_then(|file| cache::Stamp::for_file(&file, item.size))
                .as_ref()
                == Some(stamp);
        }
        let path = item
            .path
            .write_absolute_path(arena, files.base_path, &mut self.path);
        std::fs::metadata(path).is_ok_and(|meta| {
            meta.len() == item.size && cache::Stamp::new(&meta).as_ref() == Some(stamp)
        })
    }

    #[inline]
    pub(crate) fn search(
        &mut self,
        item: &FileItem,
        arena: ArenaView,
        #[cfg(unix)] mut literal: Option<&LiteralFilter>,
        mut search: impl FnMut(&[u8]) -> Vec<GrepMatch>,
    ) -> Option<Vec<GrepMatch>> {
        if item.is_binary() {
            return None;
        }
        let files = self.files;
        let dir = files.base_dir.as_ref();
        if item.size_needs_stat() {
            return files.read_current(item, arena, &mut self.bytes).map(search);
        }
        if item.size == 0 || item.size > files.limit {
            return None;
        }
        #[cfg(unix)]
        let mut promote = None;
        #[cfg(not(windows))]
        if let Some(cached) = item.content.get() {
            // A watcher cannot invalidate edits made before it started.
            let current = match &cached.stamp {
                Some(stamp) => self.is_current(item, arena, stamp),
                None => files.watched,
            };
            if !current {
                return files.read_current(item, arena, &mut self.bytes).map(search);
            }
            match &cached.bytes {
                #[cfg(unix)]
                cache::Storage::Lines(lines) => {
                    if let Some(filter) = literal
                        && let Some(result) = lines.search(filter, &mut search)
                    {
                        return Some(result);
                    }
                    // Repeated scans for unrelated terms justify keeping more complete small files.
                    let limit = files
                        .cache_limit
                        .saturating_mul(4)
                        .min(FRESH_MMAP_THRESHOLD);
                    if item.size <= limit && lines.should_cache_file(literal) {
                        promote = Some((cached, literal.take()));
                    } else if item.size > limit && literal.is_some() && lines.has_context() {
                        // A windowed scan can remember a miss without losing the previous hit.
                        promote = Some((cached, None));
                    } else if item.size <= files.cache_limit
                        || !matches!(lines, CachedLines::Blocks(_))
                    {
                        item.discard_cached(files.budget, &cached);
                    } else if literal.is_some() && item.size <= files.budget.max_bytes {
                        // A line too long for the scanner needs a full read. Cache that fallback.
                        promote = Some((cached, None));
                    }
                }
                cache::Storage::Owned(_) => {
                    return cached
                        .may_contain(self.required_byte)
                        .then(|| search(&cached));
                }
            }
        }

        let file = item.path.open_for_search(
            arena,
            files.base_path,
            dir,
            files.follow_symlinks,
            &mut self.path,
        )?;
        // Keep small files for regex and context edits within their share of the cache.
        #[cfg(unix)]
        if literal.is_some_and(|filter| item.size <= files.cache_limit.min(filter.whole_file_limit))
        {
            literal = None;
        }
        #[cfg(unix)]
        if let Some(filter) = literal
            && let Some(matches) =
                filter.search_large(files.budget, &file, item, &mut self.window, &mut search)
        {
            return Some(matches);
        }
        #[cfg(not(windows))]
        let preferred = files.cache_limit;
        // When the window cannot answer the query, try to keep the full read.
        #[cfg(unix)]
        let preferred = literal.map_or(preferred, |_| item.size);
        #[cfg(not(windows))]
        let eligible = files.budget.can_cache(item.size, preferred);
        // Replacing saved lines releases a slot. The final reservation still checks both limits.
        #[cfg(unix)]
        let eligible = eligible || promote.is_some();
        #[cfg(not(windows))]
        let stamp = if eligible && !files.watched {
            cache::Stamp::for_file(&file, item.size)
        } else {
            None
        };
        #[cfg(not(windows))]
        let eligible = eligible && (files.watched || stamp.is_some());
        let buf = &mut self.bytes;
        let bytes = file_io::read_bounded(&file, item.size, files.limit, buf)?;
        #[cfg(unix)]
        if let Some((cached, filter)) = promote {
            if let Some(filter) = filter
                && filter.context != 0
                && let cache::Storage::Lines(lines) = &cached.bytes
                && bytes.len() as u64 == item.size
                && cache::Stamp::for_file(&file, item.size) == cached.stamp
                && lines.remember_miss(filter, bytes)
            {
                return Some(Vec::new());
            }
            item.discard_cached(files.budget, &cached);
        }
        let result = search(bytes);
        #[cfg(not(windows))]
        if eligible && bytes.len() as u64 == item.size {
            item.cache_bytes(files.budget, stamp, || {
                if item.size >= FRESH_MMAP_THRESHOLD {
                    std::mem::take(buf).into_boxed_slice()
                } else {
                    buf.as_slice().into()
                }
            });
        }
        Some(result)
    }
}

impl Constrainable for FileItem {
    #[inline]
    fn has_extension(&self, arena: ArenaView, extension: &str, _scratch: &mut String) -> bool {
        self.path.has_extension(arena, extension)
    }

    #[inline]
    fn write_file_name(&self, arena: ArenaView, out: &mut String) {
        self.path.write_filename_to(arena, out);
    }

    #[inline]
    fn append_relative_path(&self, arena: ArenaView, out: &mut Vec<u8>) {
        self.path.append_bytes(arena, out);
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

#[cfg_attr(test, derive(PartialEq))]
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

    #[cfg(not(windows))]
    fn can_cache(&self, size: u64, preferred_size: u64) -> bool {
        // Keep early pages hot, then favor small files on broad searches.
        let limit = if size <= preferred_size {
            self.max_bytes
        } else {
            self.max_bytes / 16
        };
        self.cached_count.load(Ordering::Relaxed) < self.max_files
            && size <= limit.saturating_sub(self.cached_bytes.load(Ordering::Relaxed))
    }

    #[cfg(not(target_os = "windows"))]
    fn try_reserve(&self, size: u64) -> bool {
        if size
            > self
                .max_bytes
                .saturating_sub(self.cached_bytes.load(Ordering::Relaxed))
        {
            return false;
        }
        let count = self
            .cached_count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(1).filter(|&next| next <= self.max_files)
            });
        if count.is_err() {
            return false;
        }
        if self
            .cached_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(size).filter(|&next| next <= self.max_bytes)
            })
            .is_err()
        {
            self.cached_count.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    #[cfg(not(target_os = "windows"))]
    fn release(&self, size: u64) {
        self.cached_count.fetch_sub(1, Ordering::Relaxed);
        self.cached_bytes.fetch_sub(size, Ordering::Relaxed);
    }

    pub fn is_exhausted(&self) -> bool {
        self.cached_count.load(Ordering::Relaxed) >= self.max_files
            || self.cached_bytes.load(Ordering::Relaxed) >= self.max_bytes
    }

    pub fn new_for_repo(file_count: usize) -> Self {
        let max_bytes = if file_count > 50_000 {
            128 * 1024 * 1024 // 128 MB
        } else if file_count > 10_000 {
            256 * 1024 * 1024 // 256 MB
        } else {
            MAX_CACHED_CONTENT_BYTES // 512 MB
        };

        Self {
            max_files: 30_000,
            max_bytes,
            max_file_size: MAX_FFFILE_SIZE,
            cached_count: AtomicUsize::new(0),
            cached_bytes: AtomicU64::new(0),
        }
    }

    /// Apply an explicit file cap verbatim, keeping the default byte caps.
    /// With a zero cap grep reads files into a reusable buffer.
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
}

impl Default for ContentCacheBudget {
    fn default() -> Self {
        Self::new_for_repo(30_000)
    }
}

#[cfg(test)]
mod content_cache_budget_tests {
    use super::*;
    use std::borrow::Cow;
    #[cfg(unix)]
    use std::ffi::OsStr;

    #[test]
    fn file_item_fits_48_bytes() {
        #[cfg(all(target_pointer_width = "64", not(windows)))]
        assert_eq!(size_of::<FileItem>(), 48);
        assert!(size_of::<FileItem>() <= 48);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cloned_files_do_not_share_cached_bytes() {
        let mut f = FileItem::new_raw(0, 0, 0, None, false);
        assert!(f.content.install(None, || vec![0; 8192].into_boxed_slice()));
        assert!(f.clone().content.get().is_none());
        let held = f.content.get().unwrap();
        assert_eq!(f.content.clear(), Some(8192));
        assert!(f.content.get().is_none());
        assert_eq!(held.len(), 8192);
    }

    #[cfg(not(windows))]
    #[test]
    fn metadata_edits_release_the_old_size_and_keep_the_latest_timestamp() {
        let budget = ContentCacheBudget::default();
        let mut item = FileItem::new_raw(0, 3, 8, None, false);
        item.cache_bytes(&budget, None, || Box::new(*b"old"));
        let held = item.content.get().unwrap();
        item.update_metadata(&budget, Some(11), Some(7));
        assert_eq!((item.modified, item.size), (11, 7));
        assert_eq!(&held[..], b"old");
        assert!(item.content.get().is_none());
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);

        item.cache_bytes(&budget, None, || Box::new(*b"updated"));
        item.update_metadata(&budget, Some(9), None);
        assert_eq!((item.modified, item.size), (11, 7));
        assert!(item.content.get().is_none());
        item.update_metadata(&budget, None, Some(0));
        assert_eq!((item.modified, item.size), (11, 0));
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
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
        let short = file
            .path
            .write_absolute_path(arena, Path::new("a"), &mut buf);
        assert!(matches!(short, Cow::Borrowed(_)));
        assert_eq!(short.as_ref(), Path::new("a").join(relative));
        for n in [PATH_BUF_SIZE - 2, PATH_BUF_SIZE + 1] {
            let base = PathBuf::from("x".repeat(n));
            let absolute = file.path.write_absolute_path(arena, &base, &mut buf);
            assert_eq!(absolute.as_ref(), base.join(relative));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let base = Path::new(OsStr::from_bytes(b"dir/\xff"));
            let absolute = file.path.write_absolute_path(arena, base, &mut buf);
            assert_eq!(absolute.as_ref(), base.join(relative));
        }
    }

    #[cfg(unix)]
    #[test]
    fn parallel_cache_fill_and_invalidation_count_once() {
        let root = tempfile::tempdir().unwrap();
        let budget = ContentCacheBudget::default();
        let path = "cached.txt";
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let cached = store.add_file_immediate(path, 0);
        for size in [MMAP_THRESHOLD + 1, FRESH_MMAP_THRESHOLD + 1] {
            let bytes = vec![42; size as usize];
            std::fs::write(root.path().join(path), &bytes).unwrap();
            let mut file = FileItem::new_raw(0, size, 0, None, false);
            file.set_path(cached.clone());
            let barrier = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        barrier.wait();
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

    #[cfg(not(windows))]
    #[test]
    fn broad_search_can_cache_early_pages_within_the_byte_budget() {
        let budget = ContentCacheBudget::new_for_repo(21_000);
        let small = 32 * 1024;
        let large = 256 * 1024;
        let share = budget.max_bytes / 16;
        assert!(budget.try_reserve(share - large));
        assert!(budget.can_cache(large, small));
        assert!(!budget.can_cache(large + 1, small));
        assert!(budget.try_reserve(large));
        assert!(budget.can_cache(small, small));
        assert!(budget.can_cache(large, large));
    }

    #[cfg(unix)]
    #[test]
    fn broad_search_reads_large_files_without_crowding_out_small_files() {
        let root = tempfile::tempdir().unwrap();
        let budget = ContentCacheBudget::from_overrides(4, 64 * 1024, 0).unwrap();
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(2);
        let large = vec![b'x'; 48 * 1024];
        let mut first = FileItem::new_raw(0, large.len() as u64, 0, None, false);
        let mut second = FileItem::new_raw(0, 4, 0, None, false);
        first.set_path(store.add_file_immediate("large", 0));
        second.set_path(store.add_file_immediate("small", 0));
        std::fs::write(root.path().join("large"), &large).unwrap();
        std::fs::write(root.path().join("small"), b"tiny").unwrap();
        let arena = store.as_arena_ptr();
        let reader = SearchFiles::new(root.path(), &budget, 4, MAX_FFFILE_SIZE, false, true);
        assert_eq!(reader.read(&first, arena).unwrap(), large);
        assert_eq!(reader.read(&second, arena).unwrap(), b"tiny");
        assert!(second.content.get().unwrap().stamp.is_none());
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 4);
        assert!(
            first
                .get_cached_content(arena, root.path(), &budget)
                .is_some()
        );
        let limited = SearchFiles::new(root.path(), &budget, 1, 1024, false, true);
        assert!(limited.read(&first, arena).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn watching_does_not_validate_a_snapshot_taken_before_startup() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        let budget = ContentCacheBudget::default();
        let mut paths = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let mut file = FileItem::new_raw(0, 3, 0, None, false);
        file.set_path(paths.add_file_immediate("file", 0));
        let arena = paths.as_arena_ptr();
        let reader = |watched| SearchFiles::new(root.path(), &budget, 1, 1024, false, watched);
        std::fs::write(&path, b"old").unwrap();
        assert_eq!(reader(false).read(&file, arena).unwrap(), b"old");
        assert!(file.content.get().is_some());
        std::fs::write(&path, b"changed").unwrap();
        assert_eq!(reader(true).read(&file, arena).unwrap(), b"changed");
    }

    #[cfg(unix)]
    #[test]
    fn truncating_a_cached_file_cannot_change_an_active_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file.txt");
        let size = MMAP_THRESHOLD as usize * 2;
        let budget = ContentCacheBudget::default();
        let mut file = FileItem::new_raw(0, size as u64, 0, None, false);
        let mut paths = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        file.set_path(paths.add_file_immediate("file.txt", 0));
        let arena = paths.as_arena_ptr();
        std::fs::write(&path, vec![b'a'; size]).unwrap();
        let held = file.get_cached_content(arena, tmp.path(), &budget).unwrap();
        std::fs::write(&path, b"").unwrap();
        file.invalidate_mmap(&budget);
        assert!(held.iter().all(|&b| b == b'a'));
        assert!(
            file.get_cached_content(arena, tmp.path(), &budget)
                .is_none()
        );
        std::fs::write(&path, vec![b'b'; size]).unwrap();
        let next = file.get_cached_content(arena, tmp.path(), &budget).unwrap();
        assert!(next.iter().all(|&b| b == b'b'));
        assert_eq!(held.len(), next.len());
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), size as u64);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn full_and_empty_reservations_return_both_credits() {
        let budget = ContentCacheBudget::unlimited();
        assert!(!ContentCacheBudget::zero().try_reserve(0));
        assert!(budget.try_reserve(u64::MAX));
        assert!(budget.is_exhausted());
        assert!(!budget.try_reserve(1));
        assert!(budget.try_reserve(0));
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 2);
        budget.release(0);
        budget.release(u64::MAX);
        assert!(!budget.is_exhausted());
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn interleaved_reservations_and_refunds_drain_the_budget() {
        let budget = ContentCacheBudget::from_overrides(3, 19, 0).unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for size in [0, 1, 4, 5, 7, 11, 19, 20] {
                let budget = &budget;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for _ in 0..256 {
                        if budget.try_reserve(size) {
                            assert!((1..=3).contains(&budget.cached_count.load(Ordering::Relaxed)));
                            assert!(
                                (size..=19).contains(&budget.cached_bytes.load(Ordering::Relaxed))
                            );
                            budget.release(size);
                        }
                    }
                });
            }
        });
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn reservations_at_the_byte_limit_cannot_wrap() {
        let budget = ContentCacheBudget::unlimited();
        assert!(budget.try_reserve(u64::MAX - 1));
        assert!(!budget.is_exhausted());
        assert!(!budget.try_reserve(2));
        assert!(budget.try_reserve(1));
        assert!(budget.is_exhausted());
        assert!(!budget.try_reserve(1));
        budget.release(1);
        budget.release(u64::MAX - 1);
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 0);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn parallel_reservations_respect_both_cache_limits() {
        for (files, bytes) in [(2, 64), (16, 9)] {
            let budget = ContentCacheBudget::from_overrides(files, bytes, 0).unwrap();
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        start.wait();
                        budget.try_reserve(4);
                    });
                }
            });
            assert_eq!(budget.cached_count.load(Ordering::Relaxed), 2);
            assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 8);
            assert!(!budget.can_cache(4, 4));
            budget.release(4);
            assert!(budget.can_cache(4, 4));
            assert!(budget.try_reserve(4));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cached_paths_check_identity_size_and_symlinks_with_or_without_a_base_dir() {
        let root = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(root.path().join("data")).unwrap();
        file.set_len(7).unwrap();
        std::os::unix::fs::symlink("data", root.path().join("link")).unwrap();
        let stamp = Stamp::for_file(&file, 7).unwrap();
        let other = tempfile::tempfile().unwrap();
        other.set_len(7).unwrap();
        let different = Stamp::for_file(&other, 7).unwrap();
        let budget = ContentCacheBudget::default();

        for (path, symlink) in [("data", false), ("link", true)] {
            let mut item = FileItem::new_raw(0, 7, 0, None, false);
            let (store, paths) = crate::simd_path::build_chunked_path_store_from_strings(
                &[path.to_string()],
                std::slice::from_ref(&item),
            );
            let arena = store.as_arena_ptr();
            item.set_path(paths.into_iter().next().unwrap());
            for follow in [true, false] {
                let mut files = SearchFiles::new(root.path(), &budget, 1, 100, follow, false);
                for use_dir in [true, false] {
                    if !use_dir {
                        files.base_dir = None;
                    }
                    let mut reader = files.reader(0);
                    assert_eq!(reader.is_current(&item, arena, &stamp), follow || !symlink);
                    assert!(!reader.is_current(&item, arena, &different));
                    item.size = 8;
                    assert!(!reader.is_current(&item, arena, &stamp));
                    item.size = 7;
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn caching_a_large_read_releases_the_worker_buffer() {
        let root = tempfile::tempdir().unwrap();
        let budget = ContentCacheBudget::default();
        let files = SearchFiles::new(root.path(), &budget, 1, MAX_FFFILE_SIZE, false, true);
        let mut reader = files.reader(0);
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let path = store.add_file_immediate("file", 0);
        for size in [FRESH_MMAP_THRESHOLD - 1, FRESH_MMAP_THRESHOLD] {
            std::fs::write(root.path().join("file"), vec![b'x'; size as usize]).unwrap();
            let mut file = FileItem::new_raw(0, size, 0, None, false);
            file.set_path(path.clone());
            reader
                .search(&file, store.as_arena_ptr(), None, |_| Vec::new())
                .unwrap();
            assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), size);
            assert_eq!(reader.bytes.capacity() == 0, size == FRESH_MMAP_THRESHOLD);
            file.invalidate_mmap(&budget);
        }
    }

    #[cfg(unix)]
    #[test]
    fn uncached_search_reads_relative_and_absolute_paths() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        let path = "nested/é file.txt";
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
            let mut reader =
                SearchFiles::new(root.path(), &budget, 1, budget.max_file_size, false, true);
            for use_dir in [true, false] {
                if !use_dir {
                    reader.base_dir = None;
                }
                let actual = reader.read(&file, store.as_arena_ptr()).unwrap();
                assert_eq!(actual, contents);
                assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);
            }
        }
    }

    #[test]
    fn cache_caps_change_only_above_repo_size_thresholds() {
        for (files, mib) in [(10_000, 512), (10_001, 256), (50_000, 256), (50_001, 128)] {
            let budget = ContentCacheBudget::new_for_repo(files);
            assert_eq!(budget.max_bytes, mib << 20);
        }
    }

    #[test]
    fn cache_overrides_inherit_each_omitted_cap() {
        let defaults = ContentCacheBudget::default();
        assert!(ContentCacheBudget::from_overrides(0, 0, 0).is_none());
        let caps = |count, bytes, size| {
            let b = ContentCacheBudget::from_overrides(count, bytes, size).unwrap();
            (b.max_files, b.max_bytes, b.max_file_size)
        };
        let (n, b, s) = (
            defaults.max_files,
            defaults.max_bytes,
            defaults.max_file_size,
        );
        assert_eq!(caps(7, 0, 0), (7, b, s));
        assert_eq!(caps(0, 99, 0), (n, 99, s));
        assert_eq!(caps(0, 0, 4), (n, b, 4));
        assert_eq!(caps(7, 99, 4), (7, 99, 4));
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
        // uncached grep is gated on max_file_size, which must survive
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
