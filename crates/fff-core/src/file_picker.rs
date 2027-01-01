//! Core file picker: filesystem indexing, background watching, and fuzzy search.
//!
//! [`FilePicker`] is the central component of fff-search. It:
//!
//! 1. **Indexes** a directory tree in a background thread, collecting every
//!    non-ignored file into a path-sorted `Vec<FileItem>`.
//! 2. **Watches** the filesystem via the `notify` crate, applying
//!    create/modify/delete events to the index in real time.
//! 3. **Owns files**: Provides a values for search and provides a good entry point for
//!    fuzzy search and live grep
//!
//! # Lifecycle
//!
//! ```text
//!   new_with_shared_state()
//!     │
//!     ├─> background scan thread ──> populates SharedPicker
//!     └─> file-system watcher    ──> live updates SharedPicker
//!
//!   search()         <── borrows &self, delegates to fuzzy_search
//!   grep()           <── static, borrows &[FileItem] (live content search)
//!   trigger_rescan() <── synchronous re-index
//!   cancel()         <── shuts down background work
//! ```
//!
//! # Thread Safety
//!
//! `FilePicker` itself is **not** `Sync`!
//! all concurrent access goes through [`crate::SharedFilePicker`]

use crate::FFFStringStorage;
use crate::constants::{MAX_OVERFLOW_FILES, PATH_BUF_SIZE};
use crate::error::Error;
use crate::frecency::{FrecencyReader, FrecencyTracker};
use crate::git::Status;
use crate::git_recency::GitRecencyConfig;
use crate::grep::{GrepContext, GrepResult, GrepSearchOptions, grep_search, multi_grep_search};
use crate::index::handle::ArenaPtr;
use crate::index::layers::{LayerStack, LayerViews, SESSION_LAYER};
use crate::index::{BigramFilter, BigramOverlay};
use crate::query_tracker::QueryTracker;
use crate::scan::{ScanConfig, ScanJob, ScanSignals};
use crate::scm::ScmWorkspace;
use crate::scm::{ScmBackend, ScmStatusWorker};
use crate::scm::{ScmStatusCache, StatusMap};
use crate::score::FileQuery;
use crate::shared::{SharedFilePicker, SharedFrecency};
use crate::simd_path::ArenaView;
use crate::types::file_io::{self, ScanFile};
use crate::types::{
    ContentCacheBudget, DirItem, DirSearchResult, FileItem, MixedItemRef, MixedSearchResult,
    PaginationArgs, ScoringContext, SearchResult,
};
use crate::walk::WalkOutput;
use crate::watch::BackgroundWatcher;
use ahash::AHashMap;
use fff_query_parser::FFFQuery;
use rayon::prelude::*;
use std::fmt::Debug;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::SystemTime;
use tracing::{Level, debug, error, info, warn};

use crate::parallelism::{SEARCH_THREAD_POOL, indexing_pool};

mod layer_ops;
mod restore_changes;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FFFMode {
    #[default]
    Neovim,
    Ai,
}

impl FFFMode {
    pub fn is_ai(self) -> bool {
        self == FFFMode::Ai
    }
}

/// Threading, pagination and scoring options for [`FilePicker::fuzzy_search`].
#[derive(Debug, Clone, Copy, Default)]
pub struct FuzzySearchOptions<'a> {
    pub max_threads: usize,
    pub current_file: Option<&'a str>,
    pub project_path: Option<&'a Path>,
    pub combo_boost_score_multiplier: i32,
    pub min_combo_count: u32,
    pub pagination: PaginationArgs,
}

#[derive(Debug)]
pub(crate) struct FileSync {
    pub(crate) git: Option<ScmWorkspace>,
    // Base path re-rooted into the main checkout when indexing a linked git worktree,
    // frecency and query history are keyed by it so all worktrees share one history
    shared_base: Option<PathBuf>,
    /// Base files laid out in two partitions, each internally sorted by
    /// (parent_dir, filename):
    ///   `files[..indexable_count]` - indexable
    ///   `files[indexable_count..base_count]` - original-unindexable
    ///   `files[base_count..]` - overflow
    files: Vec<FileItem>,
    indexable_count: usize,
    base_count: usize,
    /// Number of active present files that exists in the file system
    pub(crate) live_count: usize,
    // Sorted base directories followed by the overlay directories.
    dirs: Vec<DirItem>,
    base_dirs_count: usize,
    /// Number of dirs with at least one live file (mirrors `live_count`).
    live_dirs_count: usize,
    /// Overlay layers stacked on the base arena. Each layer owns a contiguous
    /// range of `files`/`dirs` plus its own path arena.
    layers: LayerStack,
    bigram_index: Option<Box<BigramFilter>>,
    bigram_overlay: Option<parking_lot::RwLock<BigramOverlay>>,
    // Snapshots and workers may outlive this scan.
    chunked_paths: Option<Arc<crate::simd_path::ChunkedPathStore>>,
    // The watcher reuses these rules to filter filesystem events.
    pub(crate) ignore_rules: Option<Arc<crate::walk::WalkIgnoreRules>>,
}

impl FileSync {
    pub(crate) fn new() -> Self {
        Self {
            files: Vec::new(),
            indexable_count: 0,
            base_count: 0,
            live_count: 0,
            dirs: Vec::new(),
            base_dirs_count: 0,
            live_dirs_count: 0,
            layers: LayerStack::new(0, 0),
            git: None,
            shared_base: None,
            bigram_index: None,
            bigram_overlay: None,
            chunked_paths: None,
            ignore_rules: None,
        }
    }

    #[inline]
    fn arena_base_ptr(&self) -> ArenaView<'_> {
        self.chunked_paths
            .as_ref()
            .map(|s| s.as_arena_ptr())
            .unwrap_or(ArenaView::null())
    }

    #[inline]
    fn layer_arenas(&self) -> LayerViews<'_> {
        self.layers.arenas(self.chunked_paths.as_deref())
    }

    fn checked_path<'a>(
        &self,
        layer: u8,
        path: &crate::simd_path::ChunkedString,
        buf: &'a mut [u8],
    ) -> Option<&'a str> {
        let (chunks, indices) = if layer == SESSION_LAYER {
            self.layers.session()?.parts()
        } else {
            let store = if layer == 0 {
                self.chunked_paths.as_ref()?
            } else {
                self.layers.sealed(layer)?
            };
            (store.chunks(), store.indices())
        };
        path.checked_str(chunks, indices, buf)
    }

    #[inline]
    fn get_file_mut(&mut self, index: usize) -> Option<(ArenaView<'_>, &mut FileItem)> {
        let arenas = self.layers.arenas(self.chunked_paths.as_deref());
        let file = self.files.get_mut(index)?;
        Some((arenas.get(file.layer_id()), file))
    }

    #[inline]
    fn find_file_index(&self, path: &Path, base_path: &Path) -> Option<usize> {
        // Strip base_path prefix to get the relative path. On Windows this
        // can fail for 8.3 short names or a different casing; fall back to
        // canonicalize-then-strip so watcher events still land on the right
        // `FileItem`.
        let rel_path = match path.strip_prefix(base_path) {
            Ok(r) => r.to_string_lossy(),
            Err(_) => {
                #[cfg(windows)]
                {
                    std::borrow::Cow::Owned(canonical_relative_path(path, base_path)?)
                }
                #[cfg(not(windows))]
                {
                    return None;
                }
            }
        };
        // The dir table and stored file paths are '/'-canonical; fold the
        // native relative path so the byte-wise comparisons below match.
        self.find_relative_path_index(&crate::path_utils::to_canonical_slashes(&rel_path))
    }

    fn find_base_dir_index(&self, dir: &[u8]) -> Option<usize> {
        let arena = self.arena_base_ptr();
        let mut buf = [0; PATH_BUF_SIZE];
        self.dirs[..self.base_dirs_count]
            .binary_search_by(|d| d.path.read_bytes(arena, &mut buf).cmp(dir))
            .ok()
    }

    fn find_relative_path_index(&self, path: &str) -> Option<usize> {
        self.lookup_relative_path(path, self.files.len())
    }

    fn lookup_relative_path(&self, path: &str, files_end: usize) -> Option<usize> {
        self.find_by_relative_path_with(path, files_end, |dir| self.find_base_dir_index(dir))
    }

    fn find_by_relative_path_with<'a>(
        &self,
        relative_path: &'a str,
        files_end: usize,
        find_dir: impl FnOnce(&'a [u8]) -> Option<usize>,
    ) -> Option<usize> {
        let arena = self.arena_base_ptr();
        // Split into directory (with trailing '/') and filename.
        let parent_end = relative_path
            .rfind(std::path::is_separator)
            .map(|i| i + 1)
            .unwrap_or(0);
        let (dir_rel, filename) = relative_path.as_bytes().split_at(parent_end);

        if let Some(pos) = find_dir(dir_rel)
            .and_then(|dir_idx| self.find_base_file_index(dir_idx as u32, filename, arena))
        {
            return Some(pos);
        }

        let key = (dir_rel, filename);
        for (start, end, id, layer_arena) in self.layers.file_ranges(files_end) {
            if start == end {
                continue;
            }
            let found = if id != SESSION_LAYER {
                let mut dir_buf = [0; PATH_BUF_SIZE];
                find_partitioned_file(
                    &self.files[start..end],
                    self.layers.indexable_count(id),
                    |f| f.path.dir_name_key(layer_arena, &mut dir_buf).cmp(&key),
                )
                .map(|pos| start + pos)
            } else {
                self.layers
                    .session_index()
                    .lookup(start, end, relative_path, &mut |slot, buf| {
                        self.files[slot].path.read_bytes(layer_arena, buf).len()
                    })
            };

            if found.is_some() {
                return found;
            }
        }

        None
    }

    fn find_base_file_index(
        &self,
        dir_idx: u32,
        filename: &[u8],
        arena: ArenaView,
    ) -> Option<usize> {
        let mut buf = Vec::new();
        find_partitioned_file(&self.files[..self.base_count], self.indexable_count, |f| {
            f.parent_dir_index
                .cmp(&dir_idx)
                .then_with(|| f.path.filename_bytes(arena, &mut buf).cmp(filename))
        })
    }

    // The prior scan owns its paths. Match them off the picker lock and only for files
    // that need a separate binary check.
    pub(crate) fn skip_unchanged_text(&self, files: &mut [ScanFile], arena: ArenaView) {
        if self.base_count == 0 {
            return;
        }
        let previous = self.arena_base_ptr();
        let mut buf = [0; PATH_BUF_SIZE];
        let mut parent = None;
        let mut previous_dir = None;
        for file in files {
            if !file.needs_binary_check() {
                continue;
            }
            let (dir, name) = file.path.dir_name_key(arena, &mut buf);
            if parent != Some(file.parent) {
                parent = Some(file.parent);
                previous_dir = self.find_base_dir_index(dir);
            }
            if let Some(dir) = previous_dir
                && let Some(index) = self.find_base_file_index(dir as u32, name, previous)
            {
                let old = &self.files[index];
                if !old.is_deleted()
                    && !old.is_binary()
                    && old.size == file.size
                    && old.modified == file.modified
                {
                    file.size = 0;
                }
            }
        }
    }

    fn tombstone_dirs(&mut self, prefixes: &[String]) -> bool {
        let arenas = self.layers.arenas(self.chunked_paths.as_deref());
        let (base, overlays) = self.dirs.split_at_mut(self.base_dirs_count);
        let mut buf = [0; PATH_BUF_SIZE];
        let mut removed = 0;
        // Each prefix occupies a contiguous range in the sorted base directory table.
        for prefix in prefixes {
            let start = base.partition_point(|dir| {
                dir.read_relative_path(arenas.get(dir.layer_id()), &mut buf) < prefix.as_str()
            });
            for dir in &mut base[start..] {
                let path = dir.read_relative_path(arenas.get(dir.layer_id()), &mut buf);
                if !path.starts_with(prefix) {
                    break;
                }
                removed += usize::from(dir.set_deleted(true));
            }
        }
        for dir in overlays {
            let path = dir.read_relative_path(arenas.get(dir.layer_id()), &mut buf);
            if prefixes.iter().any(|prefix| path.starts_with(prefix)) {
                removed += usize::from(dir.set_deleted(true));
            }
        }
        self.live_dirs_count -= removed;
        removed != 0
    }

    /// Restores a dir to the live state (file appeared under it again).
    fn revive_dir(&mut self, dir_id: u32) {
        let slot = dir_id as usize;
        if let Some(dir) = self.dirs.get_mut(slot)
            && dir.set_deleted(false)
        {
            self.live_dirs_count += 1;
        }
    }

    /// Finds the dir index for a '/'-canonical relative dir path
    /// (with trailing '/', empty string for the base dir itself).
    fn find_dir_index(&self, dir_rel: &str) -> Option<usize> {
        if let Some(idx) = self.find_base_dir_index(dir_rel.as_bytes()) {
            return Some(idx);
        }

        // Each overlay hashes its own range, so moving one layer keeps the
        // others' indexes. A dir pending a move reads through its own arena.
        let arenas = self.layer_arenas();
        self.layers
            .dir_lookup_ranges(self.dirs.len())
            .find_map(|(start, end, index)| {
                index.lookup(start, end, dir_rel, &mut |slot, buf| {
                    let dir = &self.dirs[slot];
                    dir.path.read_bytes(arenas.get(dir.layer_id()), buf).len()
                })
            })
    }

    fn find_or_add_dir(&mut self, dir_rel: &str) -> u32 {
        if let Some(idx) = self.find_dir_index(dir_rel) {
            return idx as u32;
        }

        let chunked = self.layers.session_mut().add_dir_immediate(dir_rel);

        let last_seg = if dir_rel.is_empty() {
            0
        } else {
            let trimmed = dir_rel.trim_end_matches(std::path::is_separator);
            trimmed
                .rfind(std::path::is_separator)
                .map(|i| i + 1)
                .unwrap_or(0) as u16
        };

        self.push_overlay_dir(DirItem::new_in_layer(chunked, last_seg, SESSION_LAYER))
    }

    fn push_overlay_dir(&mut self, dir: DirItem) -> u32 {
        let slot = self.dirs.len() as u32;
        self.dirs.push(dir);
        self.live_dirs_count += 1;
        slot
    }
}

impl FileItem {
    pub fn new(path: PathBuf, base_path: &Path, git_status: Option<Status>) -> (Self, String) {
        let metadata = std::fs::metadata(&path).ok();
        Self::new_with_metadata(path, base_path, git_status, metadata.as_ref())
    }

    /// Create a FileItem using pre-fetched metadata to avoid a redundant stat syscall.
    /// Returns `(FileItem, relative_path)`. The FileItem's `path` field is
    /// empty; callers must populate it via `set_path` or `build_chunked_path_store_and_assign`.
    fn new_with_metadata(
        path: PathBuf,
        base_path: &Path,
        git_status: Option<Status>,
        metadata: Option<&std::fs::Metadata>,
    ) -> (Self, String) {
        let path_buf = pathdiff::diff_paths(&path, base_path).unwrap_or_else(|| path.clone());
        // The index is '/'-canonical on every platform; fold native separators.
        let relative_path =
            crate::path_utils::to_canonical_slashes(&path_buf.to_string_lossy()).into_owned();

        let (size, modified) = match metadata {
            Some(metadata) => {
                let size = metadata.len();
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());

                (size, modified)
            }
            None => (0, 0),
        };

        let is_binary = is_binary_file(&path);

        let filename_start = relative_path
            .rfind(std::path::is_separator)
            .map(|i| i + 1)
            .unwrap_or(0) as u16;

        let mut item = Self::new_raw(filename_start, size, modified, git_status, is_binary);
        item.mark_definition_language(&relative_path);
        (item, relative_path)
    }

    /// Create a FileItem with an empty ChunkedString from a path on disk.
    ///
    /// Returns `(file_item, relative_path_string)`. The relative path must be
    /// kept alongside the FileItem until `build_chunked_path_store_and_assign`
    /// populates each item's `path` field from the shared arena.
    pub fn new_from_walk(
        path: &Path,
        base_path: &Path,
        git_status: Option<Status>,
        metadata: Option<&std::fs::Metadata>,
    ) -> (Self, String) {
        let (size, modified) = match metadata {
            Some(metadata) => {
                let size = metadata.len();
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                (size, modified)
            }
            None => (0, 0),
        };

        Self::new_from_walk_parts(path, base_path, git_status, size, modified)
    }

    /// Like [`Self::new_from_walk`] but takes already-extracted size and
    /// modification time (Unix seconds) instead of a `std::fs::Metadata`.
    /// Used by the zlob walker backend, which fetches metadata in bulk.
    pub fn new_from_walk_parts(
        path: &Path,
        base_path: &Path,
        git_status: Option<Status>,
        size: u64,
        modified: u64,
    ) -> (Self, String) {
        let is_binary = is_binary_file(path);

        let rel = pathdiff::diff_paths(path, base_path).unwrap_or_else(|| path.to_path_buf());
        // The index is '/'-canonical on every platform; fold native separators.
        let rel_str = crate::path_utils::to_canonical_slashes(&rel.to_string_lossy()).into_owned();
        let fname_offset = rel_str
            .rfind(std::path::is_separator)
            .map(|i| i + 1)
            .unwrap_or(0) as u16;

        let mut item = Self::new_raw(fname_offset, size, modified, git_status, is_binary);
        item.mark_definition_language(&rel_str);
        (item, rel_str)
    }

    /// Zlob-walker fast path: skip the `pathdiff::diff_paths` PathBuf alloc by
    /// taking the already-relative slice and the basename-offset that zlob's
    /// scanner computed during traversal. ~80–120 ms saved on a chromium scan
    /// (500k entries × one fewer alloc + no component walk).
    ///
    /// `relative_path` is root-relative bytes; `basename_offset` is the byte
    /// offset where the basename begins (e.g. zlob's `entry.path_bytes().len()
    /// - entry.file_name().as_os_str().as_encoded_bytes().len()` minus the
    /// `relative_offset`).
    pub fn new_from_walk_bytes(
        path: &Path,
        relative_path: &[u8],
        basename_offset: u16,
        git_status: Option<Status>,
        size: u64,
        modified: u64,
    ) -> (Self, String) {
        let is_binary = is_binary_file(path);
        // SAFETY-ish: paths on macOS/Linux are bytes; lossy conversion mirrors
        // the existing `to_string_lossy()` behavior on non-UTF8 names.
        let decoded = String::from_utf8_lossy(relative_path).into_owned();
        // The caller's offset indexes the raw bytes; re-measure it against the
        // decoded string so it never lands inside a U+FFFD (#799).
        let dir_bytes = relative_path
            .get(..basename_offset as usize)
            .unwrap_or(relative_path);
        let basename_offset = if std::str::from_utf8(dir_bytes).is_ok() {
            basename_offset
        } else {
            String::from_utf8_lossy(dir_bytes).len() as u16
        };
        let mut item = Self::new_raw(basename_offset, size, modified, git_status, is_binary);
        item.mark_definition_language(&decoded);
        (item, decoded)
    }

    pub(crate) fn update_frecency_scores(
        &mut self,
        reader: &FrecencyReader,
        arena: ArenaView,
        base_path: &Path,
        shared_base: Option<&Path>,
        mode: FFFMode,
    ) {
        let mut abs_buf = [0u8; crate::simd_path::PATH_BUF_SIZE];
        let abs = self
            .path
            .write_absolute_path(arena, base_path, &mut abs_buf);
        let access_score = match shared_base {
            Some(shared_base) => {
                let mut shared_buf = [0u8; crate::simd_path::PATH_BUF_SIZE];
                let shared = self
                    .path
                    .write_absolute_path(arena, shared_base, &mut shared_buf);
                reader.access_score(&abs, Some(&shared), mode)
            }
            None => reader.access_score(&abs, None, mode),
        };

        self.access_frecency_score = access_score as i16;
        self.modification_frecency_score =
            reader.modification_score(self.modified, self.git_status, mode) as i16;
    }
}

/// Options for creating a [`FilePicker`].
pub struct FilePickerOptions {
    pub base_path: String,
    /// Cache high-priority files and summaries of larger files during content indexing on Unix.
    pub enable_mmap_cache: bool,
    /// Build content index after the initial scan for faster content-aware filtering
    pub enable_content_indexing: bool,
    /// Mode of the picker impact the way file watcher events are handled and the scoring logic
    pub mode: FFFMode,
    /// Explicit cache budget. When `None`, the budget is auto-computed from
    /// the repo size after the initial scan completes.
    pub cache_budget: Option<ContentCacheBudget>,
    /// When disabled, rescan to refresh the file list and content index after edits.
    pub watch: bool,
    /// Follow symbolic links during file indexing
    pub follow_symlinks: bool,
    /// Allow indexing the filesystem root (`/`)
    pub enable_fs_root_scanning: bool,
    /// Allow indexing the user's home directory. Off by default for the same
    /// reason as `enable_fs_root_scanning`
    pub enable_home_dir_scanning: bool,
    /// Ranking boost for files that participated in recent commits of the
    /// current branch. Enabled with default limits unless overridden.
    pub git_recency: GitRecencyConfig,
}

impl Default for FilePickerOptions {
    fn default() -> Self {
        Self {
            base_path: ".".into(),
            enable_mmap_cache: false,
            enable_content_indexing: false,
            mode: FFFMode::default(),
            cache_budget: None,
            watch: true,
            follow_symlinks: false,
            enable_fs_root_scanning: false,
            enable_home_dir_scanning: false,
            git_recency: GitRecencyConfig::default(),
        }
    }
}

/// Controls which ignore rules a picker applies while indexing.
#[derive(Clone, Debug, Default)]
pub struct FilePickerIgnoreOptions {
    /// Extra root-relative rules. Requires the zlob walker.
    pub extra_ignore: Arc<[String]>,
    /// Skip Git integration and Git ignore rules.
    pub disable_git: bool,
    /// Skip rules from `.ignore` files.
    pub disable_ignore_files: bool,
}

pub struct FilePicker {
    pub mode: FFFMode,
    pub base_path: PathBuf,
    sync_data: FileSync,
    restore_changes: Option<Vec<restore_changes::RestoreChange>>,
    pub(crate) signals: ScanSignals,
    pub(crate) background_watcher: Option<BackgroundWatcher>,
    /// Single serialized writer for all git-status updates (scan, watcher,
    /// FFI). Owned by the picker so it exists before the first scan; its
    /// consumer thread is spawned lazily once a git workdir is discovered.
    pub(crate) scm_backend: ScmBackend,
    pub(crate) scm_status_worker: Arc<dyn ScmStatusWorker>,
    cache_budget: ContentCacheBudget,
    has_explicit_cache_budget: bool,
    scanned_files_count: Arc<AtomicUsize>,
    enable_mmap_cache: bool,
    enable_content_indexing: bool,
    watch: bool,
    follow_symlinks: bool,
    ignore_options: FilePickerIgnoreOptions,
    enable_fs_root_scanning: bool,
    enable_home_dir_scanning: bool,
    git_recency_config: GitRecencyConfig,
    trace_span: tracing::Span,
    trace_id: String,
}

impl std::fmt::Debug for FilePicker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilePicker")
            .field("base_path", &self.base_path)
            .field("sync_data", &self.sync_data)
            .field(
                "is_scanning",
                &self.signals.scanning.load(Ordering::Relaxed),
            )
            .field(
                "scanned_files_count",
                &self.scanned_files_count.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl FFFStringStorage for &FilePicker {
    fn arena_for(&self, file: &FileItem) -> ArenaPtr {
        self.file_layer(file)
            .map_or_else(ArenaPtr::null, |id| self.arena_for_layer(id))
    }

    fn arena_for_dir(&self, dir: &DirItem) -> ArenaPtr {
        self.dir_layer(dir)
            .map_or_else(ArenaPtr::null, |id| self.arena_for_layer(id))
    }

    #[inline]
    fn with_file_arena<R>(&self, file: &FileItem, f: impl FnOnce(ArenaView<'_>) -> R) -> R {
        f(self
            .file_layer(file)
            .map_or_else(ArenaView::null, |id| self.sync_data.layer_arenas().get(id)))
    }

    #[inline]
    fn with_dir_arena<R>(&self, dir: &DirItem, f: impl FnOnce(ArenaView<'_>) -> R) -> R {
        f(self
            .dir_layer(dir)
            .map_or_else(ArenaView::null, |id| self.sync_data.layer_arenas().get(id)))
    }

    #[inline]
    fn base_arena(&self) -> ArenaPtr {
        self.arena_for_layer(0)
    }

    #[inline]
    fn overflow_arena(&self) -> ArenaPtr {
        self.arena_for_layer(SESSION_LAYER)
    }

    #[inline]
    fn arena_for_layer(&self, layer: crate::index::layers::LayerId) -> ArenaPtr {
        self.sync_data
            .layers
            .handle(layer, self.sync_data.chunked_paths.as_ref())
    }
}

impl FilePicker {
    #[inline]
    fn file_layer(&self, file: &FileItem) -> Option<crate::LayerId> {
        if !self
            .get_files()
            .as_ptr_range()
            .contains(&std::ptr::from_ref(file))
        {
            let sync = &self.sync_data;
            let mut buf = [0; PATH_BUF_SIZE];
            let current = sync
                .checked_path(file.layer_id(), &file.path, &mut buf)
                .and_then(|path| sync.find_relative_path_index(path))
                .map(|i| &sync.files[i]);
            if !current.is_some_and(|f| f.layer_id() == file.layer_id() && f.path == file.path) {
                return None;
            }
        }
        Some(file.layer_id())
    }

    #[inline]
    fn dir_layer(&self, dir: &DirItem) -> Option<crate::LayerId> {
        let sync = &self.sync_data;
        if !sync.dirs.as_ptr_range().contains(&std::ptr::from_ref(dir)) {
            let mut buf = [0; PATH_BUF_SIZE];
            let current = sync
                .checked_path(dir.layer_id(), &dir.path, &mut buf)
                .and_then(|path| sync.find_dir_index(path))
                .map(|i| &sync.dirs[i]);
            if !current.is_some_and(|d| {
                d.layer_id() == dir.layer_id()
                    && d.path == dir.path
                    && d.last_segment_offset() == dir.last_segment_offset()
            }) {
                return None;
            }
        }
        Some(dir.layer_id())
    }

    pub fn base_path(&self) -> &Path {
        &self.base_path
    }

    pub fn has_git_repo(&self) -> bool {
        self.sync_data.git.is_some()
    }

    /// Ignore rules the walker assembled during the last scan (zlob backend
    /// only). The background watcher uses these to filter events without
    /// libgit2. `None` when the backend doesn't surface rules or no ignore
    /// files were present.
    pub(crate) fn ignore_rules(&self) -> Option<Arc<crate::walk::WalkIgnoreRules>> {
        self.sync_data.ignore_rules.clone()
    }

    pub fn has_mmap_cache(&self) -> bool {
        self.enable_mmap_cache
    }

    pub fn has_content_indexing(&self) -> bool {
        self.enable_content_indexing
    }

    pub fn has_watcher(&self) -> bool {
        self.watch
    }

    pub fn is_watcher_ready(&self) -> bool {
        self.background_watcher.is_some() && self.signals.watcher_ready.load(Ordering::Acquire)
    }

    pub fn follows_symlinks(&self) -> bool {
        self.follow_symlinks
    }

    /// Returns the ignore options for this picker.
    pub fn ignore_options(&self) -> &FilePickerIgnoreOptions {
        &self.ignore_options
    }

    pub fn fs_root_scanning_enabled(&self) -> bool {
        self.enable_fs_root_scanning
    }

    pub fn home_dir_scanning_enabled(&self) -> bool {
        self.enable_home_dir_scanning
    }

    pub fn git_recency_config(&self) -> GitRecencyConfig {
        self.git_recency_config
    }

    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    pub fn trace_span(&self) -> tracing::Span {
        self.trace_span.clone()
    }

    pub fn mode(&self) -> FFFMode {
        self.mode
    }

    pub fn cache_budget(&self) -> &ContentCacheBudget {
        &self.cache_budget
    }

    pub fn bigram_index(&self) -> Option<&BigramFilter> {
        self.sync_data.bigram_index.as_deref()
    }

    pub fn bigram_overlay(&self) -> Option<&parking_lot::RwLock<BigramOverlay>> {
        self.sync_data.bigram_overlay.as_ref()
    }

    pub fn get_file_mut(&mut self, index: usize) -> Option<(ArenaPtr, &mut FileItem)> {
        let data = &mut self.sync_data;
        let file = data.files.get_mut(index)?;
        let handle = data
            .layers
            .handle(file.layer_id(), data.chunked_paths.as_ref());
        Some((handle, file))
    }

    pub(crate) fn scm_workspace(&self) -> Option<&ScmWorkspace> {
        self.sync_data.git.as_ref()
    }

    /// Absolute path to the repository root if the indexed tree lives
    /// inside a git working directory. `None` for non-git bases.
    pub fn git_root(&self) -> Option<&Path> {
        self.sync_data.git.as_ref().map(|git| git.workdir.as_path())
    }

    /// Path keying the project history: frecency, query history and combo boosts.
    /// Inside a linked git worktree it is the main checkout twin of the base path.
    pub fn shared_base_path(&self) -> &Path {
        self.sync_data
            .shared_base
            .as_deref()
            .unwrap_or(&self.base_path)
    }

    /// Main checkout twin of `path` when the picker indexes a linked git worktree.
    pub fn shared_path_for(&self, path: impl AsRef<Path>) -> Option<PathBuf> {
        let shared_base = self.sync_data.shared_base.as_deref()?;
        crate::scm::shared_twin(path.as_ref(), &self.base_path, shared_base)
    }

    pub(crate) fn worktree_shared_base(&self) -> Option<&Path> {
        self.sync_data.shared_base.as_deref()
    }

    pub fn has_explicit_cache_budget(&self) -> bool {
        self.has_explicit_cache_budget
    }

    pub fn set_cache_budget(&mut self, budget: ContentCacheBudget) {
        if self.cache_budget.cached_count.load(Ordering::Relaxed) != 0 {
            for file in &mut self.sync_data.files {
                file.invalidate_mmap(&self.cache_budget);
            }
        }
        self.cache_budget = budget;
        self.has_explicit_cache_budget = true;
    }

    /// Get all indexed files sorted by path.
    /// Note: Files are stored sorted by PATH for efficient insert/remove.
    /// For frecency-sorted results, use search() which sorts matched results.
    pub fn get_files(&self) -> &[FileItem] {
        &self.sync_data.files
    }

    /// Count of live (non-tombstoned) files. O(1).
    #[inline]
    pub fn live_file_count(&self) -> usize {
        self.sync_data.live_count
    }

    pub fn get_overflow_files(&self) -> &[FileItem] {
        &self.sync_data.files[self.sync_data.base_count..]
    }

    // Files the watcher appended since the last scan; imported entries grow
    // the tables themselves and never count against the watcher cap.
    pub(crate) fn watcher_additions(&self) -> usize {
        self.files_in_layer(SESSION_LAYER).len()
    }

    /// Get the directory table (sorted by path).
    pub fn get_dirs(&self) -> &[DirItem] {
        &self.sync_data.dirs
    }

    /// Path storage bytes (owned or mapped) for the base arena, overlay arenas, and reserved slot.
    pub fn arena_bytes(&self) -> (usize, usize, usize) {
        let chunked = self
            .sync_data
            .chunked_paths
            .as_ref()
            .map_or(0, |s| s.arena_bytes());

        (chunked, self.sync_data.layers.overlay_arena_bytes(), 0)
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) fn for_each_dir(&self, mut f: impl FnMut(&Path) -> ControlFlow<()>) {
        let dir_table = &self.sync_data.dirs;
        let base = self.base_path.as_path();

        if !dir_table.is_empty() {
            let arenas = self.sync_data.layer_arenas();
            let mut path_buf = PathBuf::with_capacity(crate::simd_path::PATH_BUF_SIZE);
            let mut prev_relative_path = String::new();

            let mut scratch_buf = [0u8; crate::simd_path::PATH_BUF_SIZE];
            for dir_item in dir_table.iter() {
                if dir_item.is_deleted() {
                    continue;
                }
                let item_arena = arenas.get(dir_item.layer_id());
                let full_relative_path = dir_item.read_relative_path(item_arena, &mut scratch_buf);
                let relative_path = full_relative_path.trim_end_matches(std::path::is_separator);

                if relative_path.is_empty() {
                    // Files directly under base_path
                    prev_relative_path.clear();
                    continue;
                }

                let mut i = common_dir_prefix_len(&prev_relative_path, relative_path);
                // If we stopped on a separator, skip it — we want to start
                // emitting at the first unseen segment, not re-emit the
                // already-emitted prefix path.
                if i < relative_path.len()
                    && std::path::is_separator(relative_path.as_bytes()[i] as char)
                {
                    i += 1;
                }

                // Walk the suffix of `relative_path` one segment at a time, emitting
                // each previously unseen ancestor up to and including `relative_path`.
                while i < relative_path.len() {
                    let next_sep = relative_path[i..]
                        .find(std::path::is_separator)
                        .map(|off| i + off)
                        .unwrap_or(relative_path.len());
                    let ancestor_rel = &relative_path[..next_sep];

                    path_buf.clear();
                    path_buf.push(base);
                    path_buf.push(ancestor_rel);

                    // we can't really emit iterator here unfortunately
                    if matches!(f(path_buf.as_path()), ControlFlow::Break(())) {
                        return;
                    }

                    i = next_sep + 1;
                }

                prev_relative_path.clear();
                prev_relative_path.push_str(relative_path);
            }
            return;
        }

        // fallback that should never be happening, but it is possible to get the file
        // path from the absolute path using components api as well:
        let files = &self.sync_data.files;
        let arena = self.arena_base_ptr();
        let mut current = self.base_path.clone();
        let mut path_buf = [0u8; PATH_BUF_SIZE];

        for file in files {
            let abs = file.path.write_absolute_path(arena, base, &mut path_buf);
            let Some(parent) = abs.parent() else {
                continue;
            };
            if parent == current.as_path() {
                continue;
            }

            while current.as_path() != base && !parent.starts_with(&current) {
                current.pop();
            }

            let Ok(remainder) = parent.strip_prefix(&current) else {
                continue;
            };
            for component in remainder.components() {
                current.push(component);
                if matches!(f(current.as_path()), ControlFlow::Break(())) {
                    return;
                }
            }
        }
    }

    /// Create a new FilePicker from options.
    /// Always prefer new_with_shared_state for the consumer application, use this only if you know
    /// what you are doing. This won't spawn the backgraound watcher and won't walk the file tree.
    pub fn new(options: FilePickerOptions) -> Result<Self, Error> {
        Self::with_scm_pause(options, FilePickerIgnoreOptions::default(), Arc::default())
    }

    fn with_scm_pause(
        options: FilePickerOptions,
        ignore_options: FilePickerIgnoreOptions,
        paused: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        let path = PathBuf::from(&options.base_path);
        if !path.is_dir() {
            error!(
                "Base path is not an accessible directory: {}",
                options.base_path
            );
            return Err(Error::InvalidPath(path));
        }
        // Relative bases (".", "sub/dir") are resolved against the cwd so
        // they can be compared with the absolute paths reported by the OS
        // watcher. Purely lexical: no symlinks are resolved. The
        // `components()` pass drops interior `.` segments ("/cwd/.").
        let path = if path.is_relative() {
            std::env::current_dir()
                .map(|cwd| cwd.join(&path).components().collect())
                .unwrap_or(path)
        } else {
            path
        };
        if path.parent().is_none() && !options.enable_fs_root_scanning {
            error!("Refusing to index filesystem root: {}", path.display());
            return Err(Error::FilesystemRoot(path));
        }
        // Path equality compares components, so "~/" (as git root discovery returns it) matches too.
        if !options.enable_home_dir_scanning && dirs::home_dir().is_some_and(|home| path == home) {
            error!("Refusing to index home directory: {}", path.display());
            return Err(Error::FilesystemRoot(path));
        }

        // Windows-only: canonicalize with dunce so the base path does NOT
        // have the `\\?\` UNC prefix that `std::fs::canonicalize` adds.
        // libgit2's `repo.workdir()`
        #[cfg(windows)]
        let path = crate::path_utils::canonicalize(&path).unwrap_or(path);

        let has_explicit_budget = options.cache_budget.is_some();
        let initial_budget = options.cache_budget.unwrap_or_default();

        let trace_id = crate::log::generate_trace_id();
        let trace_span = crate::log::trace_span(&trace_id, "picker");

        let scm_backend = crate::scm::ScmBackend::configured();
        Ok(FilePicker {
            scm_backend,
            background_watcher: None,
            scm_status_worker: scm_backend.create_worker(paused),
            base_path: path,
            cache_budget: initial_budget,
            has_explicit_cache_budget: has_explicit_budget,
            signals: crate::scan::ScanSignals::default(),
            mode: options.mode,
            scanned_files_count: Arc::new(AtomicUsize::new(0)),
            sync_data: FileSync::new(),
            restore_changes: None,
            enable_mmap_cache: options.enable_mmap_cache,
            enable_content_indexing: options.enable_content_indexing,
            watch: options.watch,
            follow_symlinks: options.follow_symlinks,
            ignore_options,
            enable_fs_root_scanning: options.enable_fs_root_scanning,
            enable_home_dir_scanning: options.enable_home_dir_scanning,
            git_recency_config: options.git_recency,
            trace_span,
            trace_id,
        })
    }

    /// Create a shared picker and start background indexing and watching.
    pub fn new_with_shared_state(
        shared_picker: SharedFilePicker,
        shared_frecency: SharedFrecency,
        options: FilePickerOptions,
    ) -> Result<(), Error> {
        Self::new_with_shared_state_and_ignore_options(
            shared_picker,
            shared_frecency,
            options,
            FilePickerIgnoreOptions::default(),
        )
    }

    /// Starts background indexing with the supplied ignore options.
    pub fn new_with_shared_state_and_ignore_options(
        shared_picker: SharedFilePicker,
        shared_frecency: SharedFrecency,
        options: FilePickerOptions,
        ignore_options: FilePickerIgnoreOptions,
    ) -> Result<(), Error> {
        let extra_ignore = &ignore_options.extra_ignore;
        if !cfg!(feature = "zlob") && !extra_ignore.is_empty() {
            return Err(Error::WalkFailed(
                "extra ignore rules require the zlob walker".into(),
            ));
        }
        if !cfg!(feature = "zlob")
            && (ignore_options.disable_git || ignore_options.disable_ignore_files)
        {
            return Err(Error::WalkFailed(
                "disabling Git or .ignore files requires the zlob walker".into(),
            ));
        }
        if extra_ignore.iter().any(|rule| rule.contains('\0')) {
            return Err(Error::WalkFailed(
                "extra ignore rules cannot contain NUL bytes".into(),
            ));
        }

        let picker = Self::with_scm_pause(
            options,
            ignore_options.clone(),
            shared_picker.git_status_pause_flag(),
        )?;
        let backend = picker.scm_backend;

        info!(
            "Spawning background threads: base_path={}, warmup={}, content_indexing={}, mode={:?}",
            picker.base_path.display(),
            picker.enable_mmap_cache,
            picker.enable_content_indexing,
            picker.mode,
        );

        let content_indexing = picker.enable_content_indexing;
        let watch = picker.watch;
        let mode = picker.mode;
        let follow_symlinks = picker.follow_symlinks;
        let enable_fs_root_scanning = picker.enable_fs_root_scanning;
        let enable_home_dir_scanning = picker.enable_home_dir_scanning;

        let signals = picker.scan_signals();
        let scanned_files_counter = picker.scanned_files_counter();
        let path = picker.base_path.clone();
        let trace_span = picker.trace_span.clone();

        // Publish the initial picker with its scan already reserved.
        signals
            .scanning
            .store(true, std::sync::atomic::Ordering::Release);

        // Update the watch base before publishing the new picker.
        shared_picker.rebase_watches(&path);

        {
            let mut guard = shared_picker.write()?;
            *guard = Some(picker);
            // dropping old picker flips its `cancelled` flag → bg threads exit cleanly
        }

        ScanJob::new_initial(
            backend,
            shared_picker,
            shared_frecency,
            path,
            mode,
            signals,
            scanned_files_counter,
            trace_span,
            ScanConfig {
                content_indexing,
                watch,
                install_watcher: true,
                follow_symlinks,
                ignore_options,
                enable_fs_root_scanning,
                enable_home_dir_scanning,
            },
        )
        .spawn();

        Ok(())
    }

    /// Synchronous filesystem scan — populates `self` with indexed files.
    ///
    /// Use this when you need direct access to the picker without shared state:
    /// ```ignore
    /// let mut picker = FilePicker::new(options)?;
    /// picker.collect_files()?;
    /// // picker.get_files() is now populated
    /// ```
    pub fn collect_files(&mut self) -> Result<(), Error> {
        if self.is_scan_active()
            || self
                .signals
                .post_scan_indexing_active
                .load(Ordering::Acquire)
        {
            return Err(Error::IndexBusy);
        }
        let _scanning = crate::scan::ScanningGuard::new(&self.signals);
        self.scanned_files_count.store(0, Ordering::Relaxed);

        let git = FileSync::discover_scm(
            self.scm_backend,
            &self.base_path,
            self.ignore_options.disable_git,
        );
        let empty_frecency = SharedFrecency::default();
        let config = &self.git_recency_config;
        let (sync, status, recency) = std::thread::scope(|scope| {
            let mut status = None;
            let mut recency = None;
            if let Some(workspace) = &git {
                status = Some(scope.spawn(|| {
                    workspace
                        .open()
                        .and_then(|repo| repo.status(false))
                        .inspect_err(|e| tracing::error!(?e, "Failed to read SCM status"))
                        .ok()
                }));
                if config.enabled && config.max_commits > 0 {
                    recency = Some(scope.spawn(|| {
                        workspace
                            .open()
                            .ok()?
                            .recency(config, &workspace.git_path(&self.base_path))
                    }));
                }
            }
            let sync = FileSync::walk_filesystem(
                &self.base_path,
                git.clone(),
                &self.scanned_files_count,
                &empty_frecency,
                self.mode,
                self.follow_symlinks,
                &self.ignore_options,
            );
            (
                sync,
                status.and_then(|task| task.join().ok().flatten()),
                recency.and_then(|task| task.join().ok().flatten()),
            )
        });
        let sync = sync?;

        self.commit_new_sync(sync);

        if let Some(status) = status {
            self.update_git_statuses(status, &empty_frecency)?;
        }
        if let Some(scores) = recency {
            self.apply_git_recency(Some(&scores));
        }

        Ok(())
    }

    /// Search files, optionally boosting the previous selection for this query.
    pub fn fuzzy_search<'q>(
        &self,
        query: &'q FFFQuery<'q>,
        query_tracker: Option<&QueryTracker>,
        options: FuzzySearchOptions<'q>,
    ) -> SearchResult<'_> {
        self.search_files(&options.context(query, query_tracker), true)
    }

    #[tracing::instrument(skip_all, name = "Fuzzy file search", fields(query = context.query.raw_query))]
    fn search_files(&self, context: &ScoringContext, highlights: bool) -> SearchResult<'_> {
        let files = self.get_files();
        let time = std::time::Instant::now();
        let arenas = self.sync_data.layer_arenas();
        let overlay_ranges = self.sync_data.layers.file_ranges(files.len());
        let mut query = FileQuery::new(context);
        let (items, scores, total_matched) =
            query.search(files, self.sync_data.base_count, arenas, &overlay_ranges);
        let match_byte_offsets = if highlights {
            query.highlights(&items, arenas)
        } else {
            Vec::new()
        };
        info!(
            query = ?context.query,
            completed_in = ?time.elapsed(),
            total_matched,
            returned_count = items.len(),
            pagination = ?context.pagination,
            "Fuzzy search completed",
        );
        SearchResult {
            items,
            scores,
            match_byte_offsets,
            total_matched,
            total_files: self.live_file_count(),
            location: context.query.location,
        }
    }

    /// Search directories by fuzzy match quality and frecency.
    pub fn fuzzy_search_directories<'q>(
        &self,
        query: &'q FFFQuery<'q>,
        options: FuzzySearchOptions<'q>,
    ) -> DirSearchResult<'_> {
        self.search_dirs(&options.context(query, None))
    }

    fn search_dirs(&self, context: &ScoringContext) -> DirSearchResult<'_> {
        let time = std::time::Instant::now();
        let (items, scores, total_matched) = crate::score::fuzzy_match_and_score_dirs(
            self.get_dirs(),
            context,
            self.sync_data.layer_arenas(),
        );
        info!(
            query = ?context.query,
            completed_in = ?time.elapsed(),
            total_matched,
            returned_count = items.len(),
            "Directory search completed",
        );
        DirSearchResult {
            items,
            scores,
            total_matched,
            total_dirs: self.sync_data.live_dirs_count,
        }
    }

    /// Search files and directories together. A trailing separator selects only directories.
    /// Use `DirSearchConfig` to keep a trailing slash in the fuzzy query.
    pub fn fuzzy_search_mixed<'q>(
        &self,
        query: &'q FFFQuery<'q>,
        query_tracker: Option<&QueryTracker>,
        options: FuzzySearchOptions<'q>,
    ) -> MixedSearchResult<'_> {
        let offset = options.pagination.offset;
        let limit = match options.pagination.limit {
            0 => 100,
            n => n,
        };
        let dirs_only =
            query.raw_query.ends_with(std::path::MAIN_SEPARATOR) || query.raw_query.ends_with('/');
        let mut context = options.context(query, query_tracker.filter(|_| !dirs_only));
        // Preserve the candidate window and file-first input order used to break ties.
        context.pagination = PaginationArgs {
            offset: 0,
            limit: offset.saturating_add(limit).saturating_mul(2),
        };
        let dirs = self.search_dirs(&context);
        let files = if dirs_only {
            SearchResult::default()
        } else {
            self.search_files(&context, false)
        };
        let mut merged: Vec<_> = files
            .items
            .into_iter()
            .map(MixedItemRef::File)
            .zip(files.scores)
            .chain(
                dirs.items
                    .into_iter()
                    .map(MixedItemRef::Dir)
                    .zip(dirs.scores),
            )
            .collect();
        if !dirs_only {
            merged.sort_unstable_by_key(|(_, score)| std::cmp::Reverse(score.total));
        }
        let (items, scores) = merged.into_iter().skip(offset).take(limit).unzip();
        MixedSearchResult {
            items,
            scores,
            total_matched: files.total_matched + dirs.total_matched,
            total_files: self.live_file_count(),
            total_dirs: dirs.total_dirs,
            location: query.location,
        }
    }

    /// Filter by one literal glob and rank the matches by frecency.
    pub fn glob<'p>(
        &'p self,
        pattern: &'p str,
        options: FuzzySearchOptions<'p>,
    ) -> SearchResult<'p> {
        let query = FFFQuery {
            raw_query: pattern,
            constraints: vec![fff_query_parser::Constraint::Glob(pattern)],
            fuzzy_query: fff_query_parser::FuzzyQuery::Empty,
            location: None,
        };

        self.fuzzy_search(&query, None, options)
    }

    /// Perform a live grep search across indexed files.
    ///
    /// If `options.abort_signal` is set it overrides the picker's internal
    /// cancellation flag, giving the caller full control over when to stop.
    pub fn grep(&self, query: &FFFQuery<'_>, options: &GrepSearchOptions) -> GrepResult<'_> {
        self.with_grep(options, |ctx| grep_search(ctx, query, options))
    }

    /// Multi-pattern grep search across indexed files.
    pub fn multi_grep(
        &self,
        patterns: &[&str],
        constraints: &[fff_query_parser::Constraint<'_>],
        options: &GrepSearchOptions,
    ) -> GrepResult<'_> {
        self.with_grep(options, |ctx| {
            multi_grep_search(ctx, patterns, constraints, options)
        })
    }

    fn with_grep<'a>(
        &'a self,
        options: &GrepSearchOptions,
        search: impl FnOnce(GrepContext<'a, '_>) -> GrepResult<'a> + Send,
    ) -> GrepResult<'a> {
        SEARCH_THREAD_POOL.install(|| {
            let overlay = self.bigram_overlay().map(|o| o.read());
            search(GrepContext {
                picker: self,
                arenas: self.sync_data.layer_arenas(),
                overlay: overlay.as_deref(),
                abort_signal: options
                    .abort_signal
                    .as_deref()
                    .unwrap_or(&self.signals.cancelled),
            })
        })
    }

    // Returns an ongoing or finisshed scan progress
    pub fn get_scan_progress(&self) -> ScanProgress {
        let scanned_count = self.scanned_files_count.load(Ordering::Relaxed);
        let is_scanning = self.signals.scanning.load(Ordering::Acquire);

        ScanProgress {
            scanned_files_count: scanned_count,
            is_scanning,
            is_watcher_ready: self.signals.watcher_ready.load(Ordering::Relaxed),
            is_warmup_complete: !is_scanning
                && !self
                    .signals
                    .post_scan_indexing_active
                    .load(Ordering::Acquire)
                && (!self.enable_content_indexing || self.sync_data.bigram_index.is_some()),
        }
    }

    pub(crate) fn set_bigram_index(&mut self, index: BigramFilter) {
        self.ensure_bigram_overlay();
        if !index.incomplete.is_empty()
            && let Some(overlay) = &mut self.sync_data.bigram_overlay
        {
            let overlay = overlay.get_mut();
            for &(idx, size) in &index.incomplete {
                if let Some(file) = self.sync_data.files.get_mut(idx)
                    && !file.is_deleted()
                    && !overlay.has_modified(idx)
                {
                    file.update_metadata(&self.cache_budget, None, Some(size));
                }
            }
        }
        self.sync_data.bigram_index = Some(Box::new(index));
    }

    fn ensure_bigram_overlay(&mut self) {
        self.sync_data.bigram_overlay.get_or_insert_with(|| {
            parking_lot::RwLock::new(BigramOverlay::new(self.sync_data.indexable_count))
        });
    }

    pub(crate) fn scan_signals(&self) -> crate::scan::ScanSignals {
        self.signals.clone()
    }

    pub(crate) fn scanned_files_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.scanned_files_count)
    }

    pub(crate) fn post_scan_snapshot(&self) -> Option<PostScanSnapshot> {
        let arena = self.sync_data.chunked_paths.clone()?;
        let flag = &self.signals.post_scan_indexing_active;
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(PostScanSnapshot {
            files: self.scan_files(),
            #[cfg(not(windows))]
            warmup: file_io::Warmup::new(&self.cache_budget, self.enable_mmap_cache),
            arena,
            indexable_count: self.sync_data.indexable_count,
            base_path: self.base_path.clone(),
            post_scan_flag: Arc::clone(flag),
        })
    }

    fn scan_files(&self) -> Vec<ScanFile> {
        ScanFile::capture(self.files_in_layer(0))
    }

    // Explicit layers outlive a rescan. Returns the replaced base so the caller can
    // compare against it and drop it off the lock.
    pub(crate) fn commit_new_sync(&mut self, sync: FileSync) -> FileSync {
        let restore_changes = self.take_restore_changes();
        if self.has_explicit_cache_budget {
            self.cache_budget.reset();
        } else {
            self.cache_budget = ContentCacheBudget::new_for_repo(sync.live_count);
        }
        let mut previous = std::mem::replace(&mut self.sync_data, sync);
        self.sync_data.adopt_overlays(&mut previous);
        // Keep watcher edits made while the new files are indexed off-lock.
        if self.enable_content_indexing {
            self.ensure_bigram_overlay();
        }
        self.replay_restore_changes(restore_changes);
        previous
    }

    #[inline]
    pub(crate) fn arena_base_ptr(&self) -> ArenaView<'_> {
        self.sync_data.arena_base_ptr()
    }

    /// Update git statuses for files, using the provided shared frecency tracker.
    pub(crate) fn update_git_statuses(
        &mut self,
        status_cache: ScmStatusCache,
        shared_frecency: &SharedFrecency,
    ) -> Result<usize, Error> {
        let Some(workspace) = &self.sync_data.git else {
            return Ok(0);
        };
        let base = workspace.git_path(&self.base_path);
        let subdir = base.strip_prefix(&workspace.workdir)?.to_string_lossy();
        let subdir = crate::path_utils::to_canonical_slashes(&subdir);
        let subdir = (!subdir.is_empty()).then_some(subdir.as_ref());
        let frecency = shared_frecency.read()?;
        let reader = frecency.as_ref().map(FrecencyTracker::reader);
        let shared_base = self.sync_data.shared_base.clone();
        let mut last_dir = None;
        let mut count = 0;
        for (path, status) in status_cache.iter() {
            count += 1;
            let Some(path) = crate::path_utils::path_in_base(path, subdir) else {
                continue;
            };
            let index = self.sync_data.find_by_relative_path_with(
                path,
                self.sync_data.files.len(),
                |dir| {
                    if let Some((previous, index)) = last_dir
                        && dir == previous
                    {
                        return index;
                    }
                    let index = self.sync_data.find_base_dir_index(dir);
                    last_dir = Some((dir, index));
                    index
                },
            );
            let Some((arena, file)) = index.and_then(|i| self.sync_data.get_file_mut(i)) else {
                continue;
            };
            file.git_status = Some(status);
            if let Some(reader) = &reader {
                file.update_frecency_scores(
                    reader,
                    arena,
                    &self.base_path,
                    shared_base.as_deref(),
                    self.mode,
                );
            }
            let score = file.access_frecency_score as i32;
            let dir_id = file.parent_dir_index;
            if let Some(dir) = self.sync_data.dirs.get(dir_id as usize) {
                dir.update_frecency_if_larger(score);
            }
        }
        Ok(count)
    }

    // Replaces every recency score with a freshly computed set. `None` zeroes
    // them, so a vanished window (orphan HEAD, repo gone) leaves no stale boost.
    pub(crate) fn apply_git_recency(&mut self, scores: Option<&AHashMap<String, i16>>) {
        if !self.git_recency_config.enabled {
            return;
        }

        for file in self.sync_data.files.iter_mut() {
            file.git_recency_score = 0;
        }

        let Some(scores) = scores else { return };

        let mut applied = 0usize;
        for (relative_path, score) in scores {
            if let Some(index) = self.sync_data.find_relative_path_index(relative_path)
                && let Some((_, file)) = self.sync_data.get_file_mut(index)
            {
                file.git_recency_score = *score;
                applied += 1;
            }
        }

        debug!(files_scored = applied, "Git recency scores applied");
    }

    pub fn update_single_file_frecency(
        &mut self,
        file_path: impl AsRef<Path>,
        frecency_tracker: &FrecencyTracker,
    ) -> Result<(), Error> {
        let path = file_path.as_ref();

        let Some(index) = self.sync_data.find_file_index(path, &self.base_path) else {
            return Ok(());
        };

        let shared_base = self.sync_data.shared_base.clone();
        if let Some((arena, file)) = self.sync_data.get_file_mut(index) {
            file.update_frecency_scores(
                &frecency_tracker.reader(),
                arena,
                &self.base_path,
                shared_base.as_deref(),
                self.mode,
            );

            // Update parent dir frecency inline (atomic, &self access).
            let score = file.access_frecency_score as i32;
            let dir_id = file.parent_dir_index;
            if let Some(dir) = self.sync_data.dirs.get(dir_id as usize) {
                dir.update_frecency_if_larger(score);
            }
        }

        Ok(())
    }

    pub fn get_file_by_path(&self, path: impl AsRef<Path>) -> Option<&FileItem> {
        self.sync_data
            .find_file_index(path.as_ref(), &self.base_path)
            .and_then(|index| self.sync_data.files.get(index))
    }

    pub fn get_mut_file_by_path(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Option<(ArenaPtr, &mut FileItem)> {
        let path = path.as_ref();
        let index = self.sync_data.find_file_index(path, &self.base_path);
        index.and_then(|i| self.get_file_mut(i))
    }

    /// Update a changed file or add it to the index. Returns `None` if a rescan is needed.
    #[tracing::instrument(skip(self),level = Level::DEBUG)]
    pub fn handle_create_or_modify(&mut self, path: impl AsRef<Path> + Debug) -> Option<&FileItem> {
        let path = path.as_ref();
        self.record_restore_upsert(path);

        if let Some(idx) = self.sync_data.find_file_index(path, &self.base_path) {
            return self.handle_file_modify(path, idx);
        }

        self.add_new_file_inner(path)
    }

    #[tracing::instrument(skip_all, fields(path = ?path), level = Level::DEBUG)]
    fn handle_file_modify(&mut self, path: &Path, pos: usize) -> Option<&FileItem> {
        let Ok(metadata) = std::fs::metadata(path) else {
            self.tombstone_file(pos);
            return None;
        };

        self.untombstone_file(pos);
        let sync = &mut self.sync_data;
        let file = sync.files.get_mut(pos)?;
        let size = metadata.len();
        let modified_time = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());

        file.update_metadata(&self.cache_budget, modified_time, Some(size));
        file.mark_edited();

        let overlay = sync
            .bigram_overlay
            .as_mut()
            .filter(|_| pos < sync.indexable_count);
        let mut keys = None;
        // A rewrite can remove NUL bytes without changing size or mtime.
        let binary = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(binary_extension_hint);
        file.set_binary(binary);
        if !file.size_needs_stat() && !binary {
            if overlay.is_some() {
                keys = read_overlay_bigrams(path, file);
            }
            if keys.is_none() {
                let mut chunk = [0; crate::types::BINARY_CLASSIFICATION_CHUNK_SIZE];
                file.detect_binary_per_byte(path, &mut chunk);
            }
        }

        if let Some(overlay) = overlay {
            overlay.get_mut().set_modified(pos, keys);
        }

        self.sync_data.files.get(pos)
    }

    /// Adds a new file to picker, if the file can not be added returns `None`
    /// which indicates that it's time to trigger a new sync
    #[tracing::instrument(skip(self))]
    pub fn add_new_file(&mut self, path: &Path) -> Option<&FileItem> {
        self.record_restore_upsert(path);
        self.add_new_file_inner(path)
    }

    fn add_new_file_inner(&mut self, path: &Path) -> Option<&FileItem> {
        if self.watcher_additions() >= MAX_OVERFLOW_FILES && !self.is_restoring_base() {
            return None;
        }
        // On Windows `pathdiff::diff_paths` is byte-wise, so a short-name
        // input never shares a prefix with the canonicalized base_path and
        // the resulting relative path becomes absolute. Canonicalize first.
        #[cfg(windows)]
        let canonical_buf: Option<PathBuf> = if path.starts_with(&self.base_path) {
            None
        } else if let Ok(c) = crate::path_utils::canonicalize(path) {
            Some(c)
        } else {
            tracing::error!(path = ?path.display(), "Failed to canonicalize file path to add");
            return None;
        };

        #[cfg(windows)]
        let path_for_index: &Path = canonical_buf.as_deref().unwrap_or(path);
        #[cfg(not(windows))]
        let path_for_index: &Path = path;

        let (file_item, rel_path) =
            FileItem::new(path_for_index.to_path_buf(), &self.base_path, None);

        // we have to perform manual classification for every new file this will be
        // batched during the scan, this is the path when the file is ad-hoc added to the sync
        file_item.detect_binary_per_byte(
            path_for_index,
            // inline chunk buf
            &mut [0u8; crate::types::BINARY_CLASSIFICATION_CHUNK_SIZE],
        );

        self.append_session_file(file_item, &rel_path)
    }

    fn append_session_file(
        &mut self,
        mut file_item: FileItem,
        rel_path: &str,
    ) -> Option<&FileItem> {
        if !crate::path_utils::fits_path_buffer(rel_path) {
            return None;
        }
        let dir_rel = &rel_path[..file_item.path.filename_offset as usize];
        let parent_dir = self.sync_data.find_or_add_dir(dir_rel);

        let chunked = self
            .sync_data
            .layers
            .session_mut()
            .add_file_immediate(rel_path, file_item.path.filename_offset);

        file_item.set_path(chunked);
        file_item.set_layer(SESSION_LAYER);
        file_item.parent_dir_index = parent_dir;

        self.sync_data.files.push(file_item);

        self.sync_data.live_count += 1;
        // Dir may have been tombstoned by an earlier removal; a new file
        // under it proves it exists again.
        self.sync_data.revive_dir(parent_dir);
        self.sync_data.files.last()
    }

    fn tombstone_file(&mut self, index: usize) {
        let file = &mut self.sync_data.files[index];
        if file.is_deleted() {
            return;
        }

        file.set_deleted(true);
        file.invalidate_mmap(&self.cache_budget);
        file.git_status = None;

        // Only base-region files participate in the bigram overlay
        if index < self.sync_data.base_count
            && let Some(overlay) = &mut self.sync_data.bigram_overlay
        {
            overlay.get_mut().delete_file(index);
        }

        self.sync_data.live_count -= 1;
    }

    fn untombstone_file(&mut self, index: usize) {
        self.sync_data.revive_file(index);
    }

    /// Marks file as deleted, make sure that if you call this yourself these changes can be reverted
    /// by the internal mechanics if the file actually exists on the disk, use only if you know that
    /// the file going to be disapperaed or if you do not have the watcher installed
    pub fn remove_file_by_path(&mut self, path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        self.record_restore_path(path, restore_changes::RestoreChange::Remove);
        if let Some(index) = self.sync_data.find_file_index(path, &self.base_path) {
            self.tombstone_file(index);
            true
        } else {
            false
        }
    }

    // TODO make this O(n)
    pub fn remove_all_files_in_dir(&mut self, dir: impl AsRef<Path>) -> usize {
        self.remove_all_files_in_dirs_inner(std::iter::once(dir.as_ref()), None)
    }

    /// Tombstones files under any of `dirs` in a single index scan.
    pub(crate) fn remove_all_files_in_dirs_with_callback<'a>(
        &mut self,
        dirs: impl IntoIterator<Item = &'a Path>,
        mut callback: impl FnMut(&Path),
    ) -> usize {
        self.remove_all_files_in_dirs_inner(dirs, Some(&mut callback))
    }

    pub(crate) fn remove_all_files_in_dirs<'a>(
        &mut self,
        dirs: impl IntoIterator<Item = &'a Path>,
    ) -> usize {
        self.remove_all_files_in_dirs_inner(dirs, None)
    }

    fn remove_all_files_in_dirs_inner<'a>(
        &mut self,
        dirs: impl IntoIterator<Item = &'a Path>,
        callback: Option<&mut dyn FnMut(&Path)>,
    ) -> usize {
        let mut dir_prefixes = Vec::new();
        for dir_path in dirs {
            let Some(relative_dir) = self
                .to_relative_path(dir_path)
                .map(|path| path.into_owned())
            else {
                continue;
            };

            if relative_dir.is_empty() {
                dir_prefixes.push(String::new());
            } else {
                // Stored relative paths are '/'-canonical on every platform.
                dir_prefixes.push(format!("{relative_dir}/"));
            }
        }

        if dir_prefixes.is_empty() {
            return 0;
        }

        let removed = self.remove_dir_prefixes(&dir_prefixes, callback);
        if let Some(changes) = &mut self.restore_changes {
            changes.push(restore_changes::RestoreChange::RemoveDirs(dir_prefixes));
        }
        removed
    }

    fn remove_dir_prefixes(
        &mut self,
        dir_prefixes: &[String],
        mut callback: Option<&mut dyn FnMut(&Path)>,
    ) -> usize {
        if !self.sync_data.tombstone_dirs(dir_prefixes) {
            return 0;
        }
        // A live file always revives its parent. Each deleted parent now identifies a removed file.
        let before = self.sync_data.live_count;
        let mut buf = [0; PATH_BUF_SIZE];
        for index in 0..self.sync_data.files.len() {
            let file = &self.sync_data.files[index];
            if file.is_deleted()
                || !self.sync_data.dirs[file.parent_dir_index as usize].is_deleted()
            {
                continue;
            }
            if let Some(callback) = callback.as_mut() {
                let arena = self.sync_data.layer_arenas().get(file.layer_id());
                callback(
                    &file
                        .path
                        .write_absolute_path(arena, &self.base_path, &mut buf),
                );
            }
            self.tombstone_file(index);
        }
        before - self.sync_data.live_count
    }

    /// Use this to prevent any substantial background threads from acquiring the locks
    pub fn cancel(&self) {
        self.signals.cancelled.store(true, Ordering::Release);
    }

    /// Stop the background filesystem watcher. Non-blocking.
    pub fn stop_background_monitor(&mut self) {
        if let Some(mut watcher) = self.background_watcher.take() {
            watcher.stop();
        }
        self.signals.watcher_ready.store(false, Ordering::Release);
    }

    /// Quick way to check if scan is going without acquiring a lock for [Self::get_scan_progress]
    pub fn is_scan_active(&self) -> bool {
        self.signals.scanning.load(Ordering::Relaxed)
    }

    pub fn is_post_scan_active(&self) -> bool {
        self.signals
            .post_scan_indexing_active
            .load(Ordering::Acquire)
    }

    /// Return a clone of the watcher-ready flag so callers can poll it without
    /// holding a lock on the picker.
    pub fn watcher_signal(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.signals.watcher_ready)
    }

    /// Convert an absolute path to a relative path string (relative to base_path).
    /// Returns None if the path doesn't start with base_path.
    ///
    /// On Windows the picker canonicalizes its base via `dunce`, so caller
    /// paths that still carry 8.3 short names or a different casing would
    /// fail a naive prefix check. Fall back to canonicalizing (or, when the
    /// file was just deleted, canonicalizing its parent) before stripping.
    fn to_relative_path<'a>(&self, path: &'a Path) -> Option<std::borrow::Cow<'a, str>> {
        if let Ok(stripped) = path.strip_prefix(&self.base_path)
            && let Some(s) = stripped.to_str()
        {
            // Callers compare against '/'-canonical stored paths.
            return Some(crate::path_utils::to_canonical_slashes(s));
        }

        #[cfg(windows)]
        {
            let rel = canonical_relative_path(path, &self.base_path)?;
            return Some(std::borrow::Cow::Owned(rel));
        }

        #[cfg(not(windows))]
        None
    }
}

impl<'a> FuzzySearchOptions<'a> {
    fn context(
        self,
        query: &'a FFFQuery<'a>,
        tracker: Option<&QueryTracker>,
    ) -> ScoringContext<'a> {
        let last_same_query_match = tracker.zip(self.project_path).and_then(|(tracker, path)| {
            tracker
                .get_last_query_entry(query.raw_query, path, self.min_combo_count)
                .ok()
                .flatten()
        });
        let mut context = ScoringContext {
            query,
            max_typos: 0,
            max_threads: match self.max_threads {
                0 => crate::parallelism::logical_threads(),
                n => n,
            },
            project_path: self.project_path,
            current_file: self.current_file,
            last_same_query_match,
            combo_boost_score_multiplier: self.combo_boost_score_multiplier,
            min_combo_count: self.min_combo_count,
            pagination: self.pagination,
        };
        context.max_typos = (context.effective_query().len() / 4).clamp(2, 6) as u16;
        context
    }
}

/// Resolve a possibly-short-name Windows path to the picker's canonical base.
/// Used by the Windows-only fallbacks in `to_relative_path` and
/// `find_file_index` so events still match tombstoned entries.
#[cfg(windows)]
fn canonical_relative_path(path: &Path, base: &Path) -> Option<String> {
    // Virtual entries and deleted subtrees can have several missing ancestors.
    for ancestor in path.ancestors() {
        match crate::path_utils::canonicalize(ancestor) {
            Ok(canonical) => {
                let mut relative = canonical.strip_prefix(base).ok()?.to_path_buf();
                if ancestor != path {
                    relative.push(path.strip_prefix(ancestor).ok()?);
                }
                return relative
                    .to_str()
                    .map(|s| crate::path_utils::to_canonical_slashes(s).into_owned());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        }
    }
    None
}

impl Drop for FilePicker {
    fn drop(&mut self) {
        // Cancel any in-flight ScanJob bound to this picker's signals so
        // it cannot mutate the replacement picker after a swap.
        self.signals.cancelled.store(true, Ordering::Release);
        // Wake the git-status consumer so it exits; never joined (it takes
        // the picker write lock, a blocking join here could deadlock).
        self.scm_status_worker.signal_shutdown();
    }
}

pub(crate) struct PostScanSnapshot {
    pub files: Vec<ScanFile>,
    #[cfg(not(windows))]
    pub warmup: file_io::Warmup,
    pub arena: Arc<crate::simd_path::ChunkedPathStore>,
    pub indexable_count: usize,
    pub base_path: PathBuf,
    post_scan_flag: Arc<AtomicBool>,
}

impl Drop for PostScanSnapshot {
    fn drop(&mut self) {
        self.post_scan_flag.store(false, Ordering::Release);
    }
}

/// A point-in-time snapshot of the file-scanning progress.
///
/// Returned by [`FilePicker::get_scan_progress`]. Useful for displaying
/// a progress indicator while the initial scan is running.
#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub scanned_files_count: usize,
    pub is_scanning: bool,
    pub is_watcher_ready: bool,
    pub is_warmup_complete: bool,
}

impl FileSync {
    pub(crate) fn discover_scm(
        backend: ScmBackend,
        base_path: &Path,
        disabled: bool,
    ) -> Option<ScmWorkspace> {
        if disabled {
            return None;
        }
        let git = backend.discover(base_path);
        match &git {
            Some(git) => {
                debug!(workdir = ?git.workdir, metadata = ?git.metadata, "Git repository found")
            }
            None => warn!("No git repository found for path: {}", base_path.display()),
        }

        git
    }

    /// Returns files immediately (searchable) and a handle to the in-progress
    /// git status computation. This avoids blocking on `git status` which can
    /// take 10+ seconds on very large repos (e.g. chromium).
    #[tracing::instrument(skip_all, name = "walk_filesystem", level = Level::INFO)]
    pub(crate) fn walk_filesystem(
        base_path: &Path,
        git: Option<ScmWorkspace>,
        synced_files_count: &Arc<AtomicUsize>,
        shared_frecency: &SharedFrecency,
        mode: FFFMode,
        follow_symlinks: bool,
        ignore_options: &FilePickerIgnoreOptions,
    ) -> Result<FileSync, Error> {
        let scan_start = std::time::Instant::now();
        info!("SCAN: Starting filesystem walk and git status (async)");

        // Walk files (the fast part, typically 2-3s even on huge repos).
        let shared_base = git.as_ref().and_then(|git| git.shared_base(base_path));
        if let Some(shared_base) = &shared_base {
            info!(
                ?shared_base,
                "Linked git worktree, sharing the main checkout history"
            );
        }
        let pool = indexing_pool();
        let walk_threads = pool.current_num_threads();

        let WalkOutput {
            dirs: mut walked_dirs,
            mut pairs,
            ignore_rules,
        } = crate::walk::walk_collect_files(
            base_path,
            git.as_ref().map(|workspace| workspace.backend),
            follow_symlinks,
            walk_threads,
            synced_files_count,
            ignore_options,
            None,
        )?;
        let ignore_rules = ignore_rules.map(Arc::new);

        // group walked dirs and files with a dir part to the same order
        pool.install(|| {
            rayon::join(
                || {
                    pairs.par_sort_unstable_by(|(a, path_a), (b, path_b)| {
                        // SAFETY: `filename_offset` is always at a character boundary
                        let (a_dir, a_file) = path_a.split_at(a.path.filename_offset as usize);
                        let (b_dir, b_file) = path_b.split_at(b.path.filename_offset as usize);
                        a_dir.cmp(b_dir).then_with(|| a_file.cmp(b_file))
                    });
                },
                || walked_dirs.par_sort_unstable(),
            );
        });
        walked_dirs.dedup();

        let mut builder = crate::simd_path::ChunkedPathStoreBuilder::new(pairs.len());
        let mut dirs = build_path_store(&mut pairs, &walked_dirs, &mut builder);
        drop(walked_dirs);

        let mut files: Vec<FileItem> = pairs.into_iter().map(|(file, _)| file).collect();
        let chunked_paths = builder.finish();
        let arena = chunked_paths.as_arena_ptr();

        // Apply frecency scores (access-based only — git status not yet available).
        // DirItem.max_access_frecency is AtomicI32, so parallel threads write directly.
        let frecency = shared_frecency
            .read()
            .map_err(|_| Error::AcquireFrecencyLock)?;

        if let Some(frecency) = frecency.as_ref() {
            let dirs_ref = &dirs;
            let shared_base = shared_base.as_deref();
            pool.install(|| {
                files.par_iter_mut().for_each_init(
                    || frecency.reader(),
                    |reader, file| {
                        file.update_frecency_scores(reader, arena, base_path, shared_base, mode);
                        let score = file.access_frecency_score as i32;
                        if score > 0 {
                            let dir_idx = file.parent_dir_index as usize;
                            if let Some(dir) = dirs_ref.get(dir_idx) {
                                dir.update_frecency_if_larger(score);
                            }
                        }
                    },
                );
            });
        }
        drop(frecency);

        let indexable_count = files.iter().filter(|file| is_indexable(file)).count();
        let mut unindexable = Vec::with_capacity(files.len() - indexable_count);
        unindexable.extend(files.extract_if(.., |file| !is_indexable(file)));
        files.extend(unindexable);

        // Ask the allocator to return freed pages to the OS.
        hint_allocator_collect(pool);

        let file_item_size = std::mem::size_of::<FileItem>();
        let files_vec_bytes = files.len() * file_item_size;
        let dir_table_bytes = dirs.len() * std::mem::size_of::<DirItem>()
            + dirs
                .iter()
                .map(|d| usize::from(d.path.byte_len))
                .sum::<usize>();

        let total_time = scan_start.elapsed();
        info!(
            "SCAN: Walk completed in {:?} ({} files, {} dirs, \
         chunked_store={:.2}MB, files_vec={:.2}MB, dirs={:.2}MB, FileItem={}B)",
            total_time,
            files.len(),
            dirs.len(),
            chunked_paths.arena_bytes() as f64 / 1_048_576.0,
            files_vec_bytes as f64 / 1_048_576.0,
            dir_table_bytes as f64 / 1_048_576.0,
            file_item_size,
        );

        let base_count = files.len();
        let base_dirs_count = dirs.len();

        files.reserve_exact(MAX_OVERFLOW_FILES);
        dirs.reserve_exact(MAX_OVERFLOW_FILES);
        Ok(FileSync {
            files,
            indexable_count,
            base_count,
            live_count: base_count,
            dirs,
            base_dirs_count,
            live_dirs_count: base_dirs_count,
            layers: LayerStack::new(base_count, base_dirs_count),
            git,
            shared_base,
            bigram_index: None,
            bigram_overlay: None,
            chunked_paths: Some(Arc::new(chunked_paths)),
            ignore_rules,
        })
    }
}

// Merge walked directories and parent paths in a single sorted pass.
fn build_path_store<'a>(
    pairs: &'a mut [(FileItem, String)],
    walked_dirs: &[String],
    chunk_storage: &mut crate::simd_path::ChunkedPathStoreBuilder,
) -> Vec<DirItem> {
    let mut dirs: Vec<DirItem> = Vec::with_capacity(walked_dirs.len() + 1);
    let mut dir_iter = walked_dirs.iter().peekable();

    // Root-level files sort first and their "" parent is never a walker dir.
    if pairs
        .first()
        .is_some_and(|(f, _)| f.path.filename_offset == 0)
    {
        push_dir_item(&mut dirs, chunk_storage, "");
    }

    // Detects contiguous same-dir runs (pairs are sorted by dir) so the
    // merge below runs once per directory, not once per file.
    let mut prev_dir: &'a str = "";
    let mut current_dir_idx: u32 = 0;

    for (file, rel) in pairs.iter_mut() {
        let rel: &'a str = rel;
        let dir_part: &'a str = &rel[..file.path.filename_offset as usize];

        if prev_dir != dir_part {
            // Flush walked dirs up to and including this file's parent,
            // keeping the table sorted for the find_dir_index binary search.
            while let Some(dir) = dir_iter.peek()
                && dir.as_str() < dir_part
            {
                push_dir_item(&mut dirs, chunk_storage, dir);
                dir_iter.next();
            }

            match dir_iter.peek() {
                Some(dir) if dir.as_str() == dir_part => {
                    push_dir_item(&mut dirs, chunk_storage, dir);
                    dir_iter.next();
                }
                // Parents the walker reported with a non-dir kind
                // (e.g. followed symlinks) aren't in the list.
                _ => push_dir_item(&mut dirs, chunk_storage, dir_part),
            }

            current_dir_idx = (dirs.len() - 1) as u32;
            prev_dir = dir_part;
        }

        file.path = chunk_storage.add_file_with_parent(rel, &dirs[current_dir_idx as usize].path);
        file.parent_dir_index = current_dir_idx;
    }

    for dir in dir_iter {
        push_dir_item(&mut dirs, chunk_storage, dir);
    }

    dirs
}

fn push_dir_item(
    dirs: &mut Vec<DirItem>,
    chunk_storage: &mut crate::simd_path::ChunkedPathStoreBuilder,
    dir_part: &str,
) {
    let dir_string = chunk_storage.add_dir_immediate(dir_part);

    // Compute last-segment offset: for "src/components/" -> 4 (points to "components/")
    let last_seg = if dir_part.is_empty() {
        0
    } else {
        let trimmed = dir_part.trim_end_matches(std::path::is_separator);
        trimmed
            .rfind(std::path::is_separator)
            .map(|i| i + 1)
            .unwrap_or(0) as u16
    };

    dirs.push(DirItem::new(dir_string, last_seg));
}

/// Fast extension-based binary detection. Avoids opening files during scan.
/// Covers the vast majority of binary files in typical repositories.
#[inline]
#[doc(hidden)]
pub fn is_known_binary_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    is_binary_extension_str(ext)
}

// Extension check, then a content sniff for extensions shared by text and binary formats.
pub(crate) fn is_binary_file(path: &Path) -> bool {
    is_known_binary_extension(path)
        && (!path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_ambiguous_binary_name)
            || starts_with_binary_content(path))
}

// `.blp` names both GTK Blueprint text and a binary texture format.
#[inline]
pub(crate) fn is_ambiguous_binary_name(name: &str) -> bool {
    let name = name.as_bytes();
    name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(b".blp")
}

pub(crate) fn binary_extension_hint(name: &str) -> bool {
    is_known_binary_extension_basename(name) && !is_ambiguous_binary_name(name)
}

pub(crate) fn starts_with_binary_content(path: &Path) -> bool {
    use std::io::Read;
    let mut chunk = [0u8; 4096];
    file_io::open_read_only(path)
        .and_then(|mut file| file.read(&mut chunk))
        .is_ok_and(|read| crate::types::detect_binary_content(&chunk[..read]))
}

/// Like [`is_known_binary_extension`] but takes a basename string directly,
/// avoiding `Path::extension()` overhead. Mirrors `Path::extension()`
/// semantics: dotfiles with no other dots → no extension. Used by the zlob
/// walker, which already has the basename slice from traversal.
#[inline]
pub(crate) fn is_known_binary_extension_basename(name: &str) -> bool {
    match name.rfind('.') {
        Some(pos) if pos > 0 && pos < name.len() - 1 => is_binary_extension_str(&name[pos + 1..]),
        _ => false,
    }
}

#[inline]
fn is_binary_extension_str(ext: &str) -> bool {
    matches!(
        ext,
        // Images
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "ico" | "webp" | "tiff" | "tif" | "avif" |
        "heic" | "heif" | "jxl" | "jp2" | "j2k" | "psd" | "icns" | "cur" | "cr2" |
        "nef" | "dng" | "tga" |
        // GPU / VFX texture formats
        "rgbe" | "hdr" | "exr" | "dds" | "ktx" | "ktx2" | "pvr" | "astc" |
        // Adobe Illustrator (PDF wrapper) / Apple webarchive / MIME HTML archive
        "ai" | "webarchive" | "mhtml" |
        // Video/Audio
        "mp4" | "avi" | "mov" | "wmv" | "mkv" | "mp3" | "wav" | "flac" | "ogg" | "m4a" |
        "aac" | "webm" | "flv" | "mpg" | "mpeg" | "wma" | "opus" | "pcm" | "reapeaks" |
        // Compressed/Archives
        "zip" | "tar" | "gz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "lz4" | "lzma" |
        "cab" | "cpio" | "jsonlz4" |
        // Packages/Installers
        "deb" | "rpm" | "apk" | "dmg" | "msi" | "iso" | "nupkg" | "whl" | "egg" |
        "appimage" | "flatpak" | "crx" | "pak" |
        // Executables/Libraries
        "exe" | "dll" | "so" | "dylib" | "o" | "a" | "lib" | "bin" | "elf" |
        // Documents (binary office formats)
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" |
        // Databases
        "db" | "sqlite" | "sqlite3" | "mdb" |
        // SQLite / LevelDB auxiliary files
        "sqlite-wal" | "sqlite-shm" | "sqlite3-wal" | "sqlite3-shm" |
        "db-wal" | "db-shm" | "ldb" |
        // Fonts
        "ttf" | "otf" | "woff" | "woff2" | "eot" |
        // Compiled/Runtime
        "class" | "pyc" | "pyo" | "wasm" | "dex" | "jar" | "war" |
        // OCaml / Swift / Objective-C build artefacts
        "cmi" | "cmt" | "cmti" | "cmx" | "nib" |
        "swiftdeps" | "swiftdeps~" | "swiftdoc" | "swiftmodule" | "swiftsourceinfo" |
        // ML/Data Science
        "npy" | "npz" | "h5" | "hdf5" | "pt" | "onnx" |
        "safetensors" | "tfrecord" | "tflite" | "gguf" | "ggml" | "joblib" |
        // 3D/Game assets (indexing also sniffs `.blp`, see `is_ambiguous_binary_name`)
        "glb" | "blend" | "blp" |
        // Gzipped-XML / binary maps
        "dia" | "bcmap" |
        // Protobuf wire format
        "pb" |
        // Data/serialized
        "parquet" | "arrow" |
        // IDE/OS metadata
        "suo"
    )
}

pub(crate) fn is_indexable(f: &FileItem) -> bool {
    !f.is_binary() && f.size > 0 && f.size <= crate::constants::MAX_INDEXABLE_FILE_SIZE as u64
}

/// Length of the longest shared directory prefix of two relative dir
/// paths (without a trailing separator), measured as the number of bytes
/// up to and including the last shared separator — plus the full shorter
/// path when it is itself a directory prefix of the longer one.
///
/// Examples:
///   `"src/components"` vs `"src/routes"`   → 4  (`"src/"` emitted once)
///   `"lib/deep/nested"` vs `"lib/deep"`   → 8  (`"lib/deep"` is a prefix)
///   `"lib/deep"` vs `"lib/deeper"`        → 4  (only `"lib/"` is shared)
///   `"lib"` vs `"src"`                    → 0
///
/// Used by [`FilePicker::for_each_watch_dir`] to avoid re-emitting
/// ancestors that were already yielded for the previous (sorted) sibling.
fn common_dir_prefix_len(a: &str, b: &str) -> usize {
    let max = a.len().min(b.len());
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let mut last_sep = 0;
    let mut i = 0;
    while i < max && a_bytes[i] == b_bytes[i] {
        if std::path::is_separator(a_bytes[i] as char) {
            last_sep = i + 1;
        }
        i += 1;
    }
    // If one string is a prefix of the other and the next byte in the
    // longer one is a separator, the full shorter path is a shared dir.
    if i == max && i > 0 {
        let longer = if a.len() > b.len() { a_bytes } else { b_bytes };
        if i < longer.len() && std::path::is_separator(longer[i] as char) {
            return i;
        }
    }
    last_sep
}

/// Default to small pages to limit idle index memory. Call at load time before allocation.
#[cfg(feature = "mimalloc-collect")]
pub extern "C" fn tune_mimalloc() {
    static TUNE: std::sync::Once = std::sync::Once::new();
    TUNE.call_once(|| {
        // SAFETY: called at load time before the first allocation. Mimalloc handles user overrides.
        #[expect(unsafe_code)]
        unsafe {
            libmimalloc_sys::mi_option_set_default(libmimalloc_sys::mi_option_large_os_pages, 0);
        }
    });
}

/// Ask the global allocator to return freed pages to the OS.
/// Enabled via the `mimalloc-collect` feature (set by fff-nvim).
/// No-op when the feature is off (tests, system allocator).
pub(crate) fn hint_allocator_collect(pool: &rayon::ThreadPool) {
    #[cfg(not(feature = "mimalloc-collect"))]
    let _ = pool;
    #[cfg(feature = "mimalloc-collect")]
    {
        // SAFETY: mi_collect collects the current thread's heap.
        #[expect(unsafe_code)]
        let collect = || unsafe { libmimalloc_sys::mi_collect(true) };
        pool.broadcast(|_| collect());
        collect();
    }
}

fn find_partitioned_file(
    files: &[FileItem],
    mid: usize,
    mut compare: impl FnMut(&FileItem) -> std::cmp::Ordering,
) -> Option<usize> {
    let (first, rest) = files.split_at(mid);
    first
        .binary_search_by(&mut compare)
        .ok()
        .or_else(|| rest.binary_search_by(compare).ok().map(|pos| mid + pos))
}

fn read_overlay_bigrams(path: &Path, item: &FileItem) -> Option<Vec<u16>> {
    if item.size > crate::constants::MAX_INDEXABLE_FILE_SIZE as u64 {
        return None;
    }
    let file = file_io::open_read_only(path).ok()?;
    let mut buf = Vec::new();
    let bytes = file_io::read_bounded(&file, item.size, item.size, &mut buf)?;
    if bytes.len() as u64 != item.size {
        return None;
    }
    if crate::types::detect_binary_content(bytes) {
        item.set_binary(true);
        return None;
    }
    Some(crate::index::extract_bigrams(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_search_preserves_pages_and_skips_files_for_trailing_slashes() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["src", "tests"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
            std::fs::write(root.path().join(dir).join("src.rs"), "text").unwrap();
        }
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.path().to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        let search = |text: &str, offset, limit| {
            let query = FFFQuery::parse(text, fff_query_parser::DirSearchConfig);
            picker.fuzzy_search_mixed(
                &query,
                None,
                FuzzySearchOptions {
                    pagination: PaginationArgs { offset, limit },
                    ..Default::default()
                },
            )
        };
        let full = search("src", 0, 0);
        assert_eq!(full.total_matched, full.items.len());
        assert!(
            full.items
                .iter()
                .any(|i| matches!(i, MixedItemRef::File(_)))
        );
        assert!(full.items.iter().any(|i| matches!(i, MixedItemRef::Dir(_))));
        assert!(full.scores.windows(2).all(|s| s[0].total >= s[1].total));
        let page = search("src", 1, usize::MAX);
        assert_eq!(page.total_matched, full.total_matched);
        assert_eq!(page.scores.len(), full.scores.len() - 1);
        assert_eq!(page.scores[0].total, full.scores[1].total);
        assert!(search("src", usize::MAX, 10).items.is_empty());

        let dirs = search("src/", 0, 0);
        assert!(!dirs.items.is_empty());
        assert!(dirs.items.iter().all(|i| matches!(i, MixedItemRef::Dir(_))));
        assert_eq!(dirs.total_files, full.total_files);
        assert_eq!(dirs.total_dirs, full.total_dirs);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rescan_bounds_paths_after_lossy_decoding() {
        use std::os::unix::ffi::OsStrExt;

        let root = tempfile::tempdir().unwrap();
        let mut dir = root.path().to_owned();
        // Each invalid byte becomes three bytes. The decoded parent takes 4086 including '/'.
        for n in [240, 240, 240, 240, 240, 160] {
            dir.push(std::ffi::OsStr::from_bytes(&vec![0xff; n]));
        }
        let fits = dir.join("valid.txt");
        let full = dir.join("longer.txt");
        let child = dir.join("subdirectory");
        std::fs::create_dir_all(&child).unwrap();
        for path in [&fits, &full, &child.join("file.txt")] {
            std::fs::write(path, "text").unwrap();
        }
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.path().to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        picker
            .sync_data
            .skip_unchanged_text(&mut picker.scan_files(), picker.arena_base_ptr());
        assert_eq!(picker.get_files().len(), 1);
        assert_eq!(
            picker.get_files()[0].path.byte_len as usize,
            PATH_BUF_SIZE - 1
        );
        assert!(
            picker
                .get_dirs()
                .iter()
                .all(|d| usize::from(d.path.byte_len) < PATH_BUF_SIZE)
        );
        assert!(picker.add_new_file(&full).is_none());
    }

    #[test]
    fn rescan_skips_only_unchanged_text_in_the_same_directory() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["a", "b"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
            std::fs::write(root.path().join(dir).join("same.txt"), b"abc").unwrap();
        }
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.path().to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let mut files = picker.scan_files();
        picker.get_files()[1].set_binary(true);
        picker
            .sync_data
            .skip_unchanged_text(&mut files, picker.arena_base_ptr());
        assert!(!files[0].needs_binary_check());
        assert!(files[1].needs_binary_check());

        let mut files = picker.scan_files();
        files[0].modified += 1;
        picker
            .sync_data
            .skip_unchanged_text(&mut files, picker.arena_base_ptr());
        assert!(files[0].needs_binary_check());
    }

    #[test]
    fn file_cannot_be_an_index_root() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let picker = FilePicker::new(FilePickerOptions {
            base_path: file.path().to_string_lossy().into_owned(),
            ..Default::default()
        });
        assert!(
            matches!(picker, Err(crate::error::Error::InvalidPath(path)) if path == file.path())
        );
    }

    #[test]
    fn grep_grown_after_walk_agrees_with_scan() {
        use crate::grep::{GrepMode, parse_grep_query};
        use std::io::Write;

        for size in [64, 1024 * 1024, crate::constants::MAX_INDEXABLE_FILE_SIZE] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("grown.txt");
            // The prefix passes the bigram check for "abcdef" but lacks its four-grams.
            let mut prefix = b"ab bc cd de ef a.c b.d c.e d.f\n".to_vec();
            prefix.resize(size, b' ');
            std::fs::write(&path, prefix).unwrap();
            std::fs::write(dir.path().join("other.txt"), "marker").unwrap();
            std::fs::write(dir.path().join("plain.txt"), "unrelated").unwrap();
            let mut picker = FilePicker::new(FilePickerOptions {
                base_path: dir.path().to_string_lossy().into_owned(),
                watch: false,
                ..Default::default()
            })
            .unwrap();
            picker.collect_files().unwrap();
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"\nabcdef marker\n")
                .unwrap();

            let opts = GrepSearchOptions::default();
            let query = parse_grep_query("abcdef");
            assert_eq!(picker.grep(&query, &opts).files_with_matches, 1);
            let index = crate::index::build_bigram_index(
                &mut picker.scan_files(),
                picker.base_path(),
                picker.arena_base_ptr(),
                crate::parallelism::indexing_pool(),
                picker.follows_symlinks(),
            );
            picker.set_bigram_index(index);
            assert_eq!(picker.grep(&query, &opts).files_with_matches, 1);
            assert_eq!(
                picker
                    .multi_grep(&["marker"], &[], &opts)
                    .files_with_matches,
                2
            );
            let opts = GrepSearchOptions {
                mode: GrepMode::Regex,
                ..opts
            };
            assert_eq!(
                picker
                    .grep(&parse_grep_query("marker$"), &opts)
                    .files_with_matches,
                2
            );
        }
    }

    #[test]
    fn watcher_edits_survive_content_index_installation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "earlier").unwrap();
        std::fs::write(dir.path().join("b.txt"), "changed").unwrap();
        std::fs::write(dir.path().join("c.txt"), "initial").unwrap();
        std::fs::write(dir.path().join("d.txt"), "changed").unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: dir.path().to_string_lossy().into_owned(),
            enable_content_indexing: true,
            watch: false,
            ..Default::default()
        })
        .unwrap();
        let sync = FileSync::walk_filesystem(
            picker.base_path(),
            None,
            &picker.scanned_files_count,
            &SharedFrecency::default(),
            picker.mode,
            false,
            &picker.ignore_options,
        )
        .unwrap();
        picker.commit_new_sync(sync);
        let resized = picker.base_path().join("c.txt");
        let missing = picker.base_path().join("d.txt");
        std::fs::write(&resized, "x").unwrap();
        std::fs::remove_file(&missing).unwrap();
        let index = crate::index::build_bigram_index(
            &mut picker.scan_files(),
            picker.base_path(),
            picker.arena_base_ptr(),
            crate::parallelism::indexing_pool(),
            picker.follows_symlinks(),
        );
        let path = picker.base_path().join("a.txt");
        std::fs::write(&path, "changed").unwrap();
        picker.handle_create_or_modify(&path).unwrap();
        std::fs::write(&resized, "now changed").unwrap();
        picker.handle_create_or_modify(&resized).unwrap();
        std::fs::write(&missing, "changed").unwrap();
        picker.set_bigram_index(index);
        let matches = picker.grep(
            &crate::grep::parse_grep_query("changed"),
            &GrepSearchOptions::default(),
        );
        assert_eq!(matches.files_with_matches, 4);
    }

    #[test]
    fn incomplete_overlay_reads_bypass_filtering_until_refreshed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut overlay = BigramOverlay::new(1);
        let mut item = FileItem::new_raw(0, 3, 0, None, false);
        overlay.modify_file(0, b"old");
        overlay.set_modified(0, read_overlay_bigrams(&path, &item));
        assert!(overlay.query_modified(b"needle").eq([0]));

        std::fs::write(&path, b"new").unwrap();
        for size in [2, 4, crate::constants::MAX_INDEXABLE_FILE_SIZE as u64 + 1] {
            item.size = size;
            assert!(read_overlay_bigrams(&path, &item).is_none());
        }
        item.size = 3;
        overlay.set_modified(0, read_overlay_bigrams(&path, &item));
        assert!(overlay.query_modified(b"needle").next().is_none());
        assert!(overlay.query_modified(b"new").eq([0]));

        std::fs::write(&path, b"a\0b").unwrap();
        assert!(read_overlay_bigrams(&path, &item).is_none());
        assert!(item.is_binary());
    }

    #[test]
    fn blueprint_text_is_searchable_while_blp_textures_stay_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("window.blp"),
            "template $Window : Gtk.Window {\n  tooltip-text: \"Needle\";\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("texture.blp"), b"BLP2\0\0\0Needle\0").unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: dir.path().to_string_lossy().into_owned(),
            enable_content_indexing: false,
            enable_mmap_cache: false,
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let query =
            fff_query_parser::QueryParser::new(fff_query_parser::AiGrepConfig).parse("Needle");
        let options = crate::grep::GrepSearchOptions {
            time_budget_ms: 0,
            ..Default::default()
        };
        let result = picker.grep(&query, &options);
        let files: Vec<_> = result
            .files
            .iter()
            .map(|f| f.relative_path(&picker))
            .collect();
        assert_eq!(files, ["window.blp"]);

        // The public extension helper keeps reporting `.blp` as binary.
        assert!(is_known_binary_extension(Path::new("window.blp")));
        for (name, binary) in [("texture.blp", true), ("window.blp", false)] {
            let (item, _) = crate::types::FileItem::new(dir.path().join(name), dir.path(), None);
            assert_eq!(item.is_binary(), binary, "{name}");
        }
    }

    #[test]
    fn refuses_home_dir_with_trailing_separator() {
        let Some(home) = dirs::home_dir() else { return };
        for base in [home.clone(), home.join("")] {
            let result = FilePicker::new(FilePickerOptions {
                base_path: base.to_string_lossy().into_owned(),
                watch: false,
                ..Default::default()
            });
            assert!(
                matches!(result, Err(Error::FilesystemRoot(_))),
                "home dir accepted as {}",
                base.display()
            );
        }
    }

    /// The watcher must watch every ancestor directory up to `base_path`,
    /// not just the immediate parents of indexed files. The dir table is
    /// built from the walker's visited dirs, so pure ancestors (dirs that
    /// contain only subdirectories) must be present and emitted exactly once.
    #[test]
    fn extract_watch_dirs_includes_pure_ancestor_dirs() {
        let dir = tempfile::tempdir().unwrap();
        // On Windows the picker canonicalizes base_path with dunce; match that
        // here so the stored dir paths line up with assertions built from
        // `base.join(..)` (which otherwise would carry an 8.3 short name).
        let base_buf = crate::path_utils::canonicalize(dir.path()).unwrap();
        let base = base_buf.as_path();

        // Tree:
        //   base/src/components/button.txt    (src/components has a file)
        //   base/src/routes/home.txt          (src/routes has a file)
        //   base/lib/deep/nested/util.txt     (lib and lib/deep have no files)
        for rel in [
            "src/components/button.txt",
            "src/routes/home.txt",
            "lib/deep/nested/util.txt",
        ] {
            let path = base.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        }

        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_str().unwrap().into(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        let mut watch_dirs: Vec<PathBuf> = Vec::new();
        picker.for_each_dir(|p| {
            watch_dirs.push(p.to_path_buf());
            std::ops::ControlFlow::Continue(())
        });
        let watch_set: std::collections::HashSet<PathBuf> = watch_dirs.iter().cloned().collect();

        // Immediate parents (in sync_data.dirs) must be present.
        for rel in ["src/components", "src/routes", "lib/deep/nested"] {
            assert!(
                watch_set.contains(&base.join(rel)),
                "expected immediate parent {rel} in watch dirs, got {watch_set:?}",
            );
        }

        // Pure-ancestor dirs (NOT in sync_data.dirs) must also be present.
        for rel in ["src", "lib", "lib/deep"] {
            assert!(
                watch_set.contains(&base.join(rel)),
                "expected pure-ancestor {rel} in watch dirs, got {watch_set:?}",
            );
        }

        // No duplicates — streaming dedup must not emit the same dir twice.
        assert_eq!(
            watch_dirs.len(),
            watch_set.len(),
            "duplicate watch dir emitted: {watch_dirs:?}",
        );

        // Base path itself is NOT walked into the result — the walker stops
        // at `current == base`. The outer `debouncer.watch(base_path, ...)`
        // call in create_debouncer covers it separately.
        assert!(
            !watch_set.contains(base),
            "base path must not be in watch dirs (covered by the top-level watch call)",
        );
    }

    /// Regression guard for #725: dirs that are EMPTY at scan time are merged
    /// into `sync_data.dirs` so they are searchable and get an inotify watch;
    /// files created in them later must be detected.
    #[test]
    fn for_each_dir_includes_empty_directories() {
        let dir = tempfile::tempdir().unwrap();
        let base_buf = crate::path_utils::canonicalize(dir.path()).unwrap();
        let base = base_buf.as_path();

        // Tree:
        //   base/init.lua                  (file directly under base)
        //   base/commands/                 (empty at scan — the #725 repro)
        //   base/src/main.rs               (src is indexed)
        //   base/src/plugins/extra/        (empty chain under an indexed dir)
        std::fs::create_dir_all(base.join("commands")).unwrap();
        std::fs::create_dir_all(base.join("src/plugins/extra")).unwrap();
        std::fs::write(base.join("init.lua"), b"x").unwrap();
        std::fs::write(base.join("src/main.rs"), b"x").unwrap();

        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_str().unwrap().into(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        let mut watch_dirs: Vec<PathBuf> = Vec::new();
        picker.for_each_dir(|p| {
            watch_dirs.push(p.to_path_buf());
            std::ops::ControlFlow::Continue(())
        });
        let watch_set: std::collections::HashSet<PathBuf> = watch_dirs.iter().cloned().collect();

        for rel in ["commands", "src/plugins", "src/plugins/extra", "src"] {
            assert!(
                watch_set.contains(&base.join(rel)),
                "expected {rel} in watch dirs, got {watch_set:?}",
            );
        }

        // Dirs covered by indexed files must not be duplicated.
        assert_eq!(
            watch_dirs.len(),
            watch_set.len(),
            "duplicate watch dir emitted: {watch_dirs:?}",
        );
    }

    #[test]
    fn partitioned_lookup_returns_the_original_file_index() {
        let files = [2, 4, 1, 3, 5].map(|size| FileItem::new_raw(0, size, 0, None, false));
        for key in 0..=6 {
            assert_eq!(
                find_partitioned_file(&files, 2, |file| file.size.cmp(&key)),
                files.iter().position(|file| file.size == key)
            );
        }
    }

    #[test]
    fn dir_table_merges_walked_dirs_with_file_parents() {
        let mut pairs: Vec<_> = [
            "src/main.rs",
            "src/deep/lib.rs",
            "root.txt",
            "linked/only.rs",
        ]
        .into_iter()
        .map(|p| FileItem::new(PathBuf::from(p), Path::new(""), None))
        .collect();
        pairs.sort_by(|(a, pa), (b, pb)| {
            pa[..a.path.filename_offset as usize]
                .cmp(&pb[..b.path.filename_offset as usize])
                .then_with(|| pa.cmp(pb))
        });

        // A followed link can have files without a directory entry from the walker.
        let walked: Vec<String> = ["empty/", "src/", "src/deep/", "src/deeper/"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let mut builder = crate::simd_path::ChunkedPathStoreBuilder::new(pairs.len());
        let dirs = build_path_store(&mut pairs, &walked, &mut builder);
        let store = builder.finish();
        let arena = store.as_arena_ptr();

        let table: Vec<String> = dirs.iter().map(|d| d.relative_path_in(arena)).collect();
        assert_eq!(
            table,
            ["", "empty/", "linked/", "src/", "src/deep/", "src/deeper/"]
        );

        for (file, original) in &pairs {
            let dir = &dirs[file.parent_dir_index as usize];
            assert_eq!(file.relative_path_in(arena), *original);
            assert_eq!(
                dir.relative_path_in(arena),
                &original[..file.path.filename_offset as usize]
            );
        }
    }

    #[test]
    fn common_dir_prefix_len_cases() {
        assert_eq!(common_dir_prefix_len("", ""), 0);
        assert_eq!(common_dir_prefix_len("", "src"), 0);
        assert_eq!(common_dir_prefix_len("lib", "src"), 0);
        assert_eq!(common_dir_prefix_len("src/components", "src/routes"), 4);
        assert_eq!(common_dir_prefix_len("lib/deep/nested", "lib/deep"), 8);
        assert_eq!(common_dir_prefix_len("lib/deep", "lib/deep/nested"), 8);
        assert_eq!(common_dir_prefix_len("lib/deep", "lib/deeper"), 4);
        assert_eq!(common_dir_prefix_len("src", "src"), 0);
        // "src" is emitted-as-dir; "src/x" extends it — full "src" is shared.
        assert_eq!(common_dir_prefix_len("src", "src/x"), 3);
    }

    #[test]
    fn directory_removal_collects_each_tombstoned_path() {
        let dir = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(dir.path()).unwrap();
        let removed_dir = base.join("removed");
        let kept = base.join("kept.txt");
        let first = removed_dir.join("a.txt");
        let second = removed_dir.join("nested/b.txt");
        std::fs::create_dir_all(second.parent().unwrap()).unwrap();
        std::fs::write(&first, b"a").unwrap();
        std::fs::write(&second, b"b").unwrap();
        std::fs::write(&kept, b"kept").unwrap();

        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        let added = removed_dir.join("session/c.txt");
        let sibling = base.join("removed-later/d.txt");
        for path in [&added, &sibling] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"new").unwrap();
            picker.handle_create_or_modify(path).unwrap();
        }
        let directories = picker.sync_data.live_dirs_count;

        let mut removed = Vec::new();
        assert_eq!(
            picker.remove_all_files_in_dirs_with_callback(
                [second.parent().unwrap(), &removed_dir, &removed_dir],
                |path| {
                    removed.push(path.to_path_buf());
                }
            ),
            3
        );
        removed.sort_unstable();
        assert_eq!(removed, [first, second, added.clone()]);
        assert_eq!(picker.remove_all_files_in_dir(&removed_dir), 0);
        assert_eq!(picker.live_file_count(), 2);
        assert_eq!(picker.sync_data.live_dirs_count, directories - 3);
        assert!(!picker.get_file_by_path(&sibling).unwrap().is_deleted());

        picker.handle_create_or_modify(&added).unwrap();
        assert_eq!(picker.sync_data.live_dirs_count, directories - 2);
        assert_eq!(picker.remove_all_files_in_dir(&removed_dir), 1);
        assert_eq!(picker.sync_data.live_dirs_count, directories - 3);

        let outside = base.parent().unwrap().join("outside");
        assert_eq!(picker.remove_all_files_in_dir(&outside), 0);
        assert!(!picker.get_file_by_path(&kept).unwrap().is_deleted());
    }
}
