use ahash::AHashMap;
use rayon::prelude::*;
use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tracing::{debug, info};

use super::{FilePicker, FileSync, is_indexable};
use crate::constants::{MAX_OVERFLOW_FILES, PATH_BUF_SIZE};
use crate::error::Error;
use crate::frecency::FrecencyTracker;
use crate::index::layers::{LayerArenas, LayerId, LayerInfo, LayerStack, SESSION_LAYER};
use crate::index::snapshot::{LayerSnapshot, SnapshotLayout, dir_name_key};
use crate::parallelism::BACKGROUND_THREAD_POOL;
use crate::simd_path::{ArenaPtr, ChunkedPathStoreBuilder};
use crate::stable_vec::StableVec;
use crate::types::{ContentCacheBudget, DirItem, FileItem};

impl FileSync {
    // Imported records are appended after the session. Move only the session above them.
    fn settle_import(&mut self, files_len: usize, dirs_len: usize) {
        let (files_end, _) = self.layers.file_range(SESSION_LAYER, files_len).unwrap();
        let (dirs_end, _) = self.layers.dir_range(SESSION_LAYER, dirs_len).unwrap();
        let added_files = self.files.len() - files_len;
        let added_dirs = self.dirs.len() - dirs_len;

        if added_dirs > 0 && dirs_end < dirs_len {
            let dirs_total = self.dirs.len();
            self.dirs
                .range_mut(dirs_end..dirs_total)
                .rotate_right(added_dirs);
            // Earlier imports can also reference a directory owned by the session.
            let total = self.files.len();
            for file in self.files.range_mut(self.base_count..total) {
                let parent = file.parent_dir_index as usize;
                if parent >= dirs_len {
                    file.parent_dir_index -= (dirs_len - dirs_end) as u32;
                } else if parent >= dirs_end {
                    file.parent_dir_index += added_dirs as u32;
                }
            }
        }
        if added_files > 0 && files_end < files_len {
            let files_total = self.files.len();
            self.files
                .range_mut(files_end..files_total)
                .rotate_right(added_files);
        }

        self.layers.shift_session(added_files, added_dirs);
    }

    // Brings a tombstoned slot back; `false` when it was already live.
    pub(super) fn revive_file(&mut self, index: usize) -> bool {
        let file = &self.files[index];
        if !file.is_deleted() {
            return false;
        }

        file.set_deleted(false);
        let parent_dir = file.parent_dir_index;
        self.live_count += 1;
        self.revive_dir(parent_dir);
        true
    }

    // `true` when the file table was reallocated, which drops its mmap caches.
    // Dirs hold no mappings, so growing them alone keeps the cache budget.
    pub(super) fn ensure_capacity(&mut self, files_extra: usize, dirs_extra: usize) -> bool {
        if self.dirs.len() + dirs_extra > self.dirs.capacity() {
            let reserve = MAX_OVERFLOW_FILES.max(self.dirs.len() / 2);
            self.dirs = self.dirs.reallocate_with_reserve(dirs_extra + reserve);
        }
        if self.files.len() + files_extra <= self.files.capacity() {
            return false;
        }
        self.files = self
            .files
            .reallocate_with_reserve(files_extra + MAX_OVERFLOW_FILES);

        true
    }

    fn attach_snapshot(&mut self, id: LayerId, snapshot: LayerSnapshot, attach: Attach) -> usize {
        let LayerSnapshot {
            label,
            store,
            mut files,
            dirs,
            layout,
        } = snapshot;
        let (files_len, dirs_len) = (self.files.len(), self.dirs.len());
        let arena = store.as_arena_ptr();
        if layout != SnapshotLayout::Sorted {
            sort_paths(&mut files, arena);
        }
        self.layers.insert_sealed(id, label, store);
        let mut dir_map: Vec<u32> = Vec::with_capacity(dirs.len());
        let mut dir_buf = [0u8; PATH_BUF_SIZE];
        for mut dir in dirs {
            if attach == Attach::Import {
                dir.reset_frecency();
            }
            let path = dir.read_relative_path(arena, &mut dir_buf);
            let idx = match self.find_dir_index(path) {
                Some(idx) => idx as u32,
                None => {
                    dir.set_layer(id);
                    self.push_overlay_dir(dir)
                        .expect("reserved snapshot directory capacity")
                }
            };
            dir_map.push(idx);
        }

        let mut added = 0;
        let mut path_buf = [0u8; PATH_BUF_SIZE];
        let mut name = String::new();
        for mut file in files {
            if attach == Attach::Import {
                file.prepare_for_restore(arena, &mut name);
            }
            let path = file.path.read_to_buf(arena, &mut path_buf);
            // A rescan leaves out the parents the index already has.
            let dir_idx = match dir_map.get(file.parent_dir_index as usize) {
                Some(&idx) => idx,
                None => match self.find_dir_index(&path[..file.path.filename_offset as usize]) {
                    Some(idx) => idx as u32,
                    None => continue,
                },
            };
            if let Some(idx) = self.lookup_relative_path(path, files_len) {
                let existing = &self.files[idx];
                if attach == Attach::Import || idx >= self.base_count || existing.is_deleted() {
                    continue;
                }
                file.git_status = existing.git_status;
                file.size = existing.size;
                file.modified = existing.modified;
                file.set_binary(existing.is_binary());
                file.set_size_needs_stat(existing.size_needs_stat());
                file.set_pending_binary(!existing.is_binary());
                self.shadowed_base_files.push(idx);
                existing.set_deleted(true);
                self.live_count -= 1;
            }

            file.set_layer(id);
            file.set_deleted(false);
            file.parent_dir_index = dir_idx;
            assert!(self.files.push(file), "reserved snapshot file capacity");
            self.live_count += 1;
            self.revive_dir(dir_idx);
            added += 1;
        }

        self.settle_import(files_len, dirs_len);
        added
    }

    fn export_layer(&self, layer: LayerId) -> Option<LayerSnapshot> {
        if layer == 0 {
            return self.export_base();
        }
        self.export_overlay(layer, |_| false)
    }

    fn export_overlay(
        &self,
        layer: LayerId,
        known: impl Fn(&str) -> bool,
    ) -> Option<LayerSnapshot> {
        let (start, end) = self.layers.file_range(layer, self.files.len())?;
        let (dir_start, dir_end) = self.layers.dir_range(layer, self.dirs.len())?;
        let arenas = self.layer_arenas();

        // Local dir table: the layer's own dirs plus every foreign parent.
        let mut local_of: AHashMap<u32, u32> = AHashMap::new();
        let mut local_dirs: Vec<(String, u32)> = Vec::new();
        let mut register = |global: u32| -> Option<()> {
            if let std::collections::hash_map::Entry::Vacant(slot) = local_of.entry(global) {
                let dir = self.dirs.get(global as usize)?;
                local_dirs.push((dir.relative_path(arenas.get(dir.layer_id())), global));
                slot.insert(u32::MAX);
            }
            Some(())
        };

        for global in dir_start..dir_end {
            if !self.dirs[global].is_deleted() {
                register(global as u32);
            }
        }
        let mut files: Vec<FileItem> = Vec::with_capacity(end - start);
        for file in self.files[start..end].iter().filter(|f| !f.is_deleted()) {
            let global = file.parent_dir_index;
            let Some(()) = register(global) else {
                continue;
            };
            files.push(file.clone());
        }

        local_dirs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut store = self.layers.sealed(layer).cloned();
        let mut dirs = Vec::with_capacity(local_dirs.len());
        for (path, global) in local_dirs {
            let dir = &self.dirs[global as usize];
            let slot = local_of.get_mut(&global).unwrap();
            if dir.layer_id() != layer {
                if known(&path) {
                    continue;
                }
                store = None;
            }
            *slot = dirs.len() as u32;
            dirs.push(dir.clone());
        }
        let store =
            store.unwrap_or_else(|| Arc::new(pack_paths(&mut files, &mut dirs, arenas).finish()));
        if layer == SESSION_LAYER {
            sort_paths(&mut files, store.as_arena_ptr());
        }
        for file in &mut files {
            file.parent_dir_index = local_of[&file.parent_dir_index];
            file.set_layer(0);
        }
        for dir in &mut dirs {
            dir.set_layer(0);
            dir.set_deleted(false);
        }
        Some(LayerSnapshot {
            label: self.layers.label(layer),
            store,
            files,
            dirs,
            layout: SnapshotLayout::Sorted,
        })
    }

    fn export_base(&self) -> Option<LayerSnapshot> {
        let store = Arc::clone(self.chunked_paths.as_ref()?);
        let mut layout = SnapshotLayout::BasePartitioned;
        let files = self.files[..self.base_count]
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.is_deleted())
            .map(|(index, file)| {
                if is_indexable(file) != (index < self.indexable_count) {
                    layout = SnapshotLayout::Unsorted;
                }
                file.clone()
            })
            .collect();
        let mut dirs: Vec<_> = self.dirs[..self.base_dirs_count].to_vec();
        let mut files: Vec<_> = files;
        if dirs.iter().any(DirItem::is_deleted) {
            // A live child still needs a parent record for path lookup.
            for file in &files {
                dirs[file.parent_dir_index as usize].set_deleted(false);
            }
            let mut slots = Vec::with_capacity(dirs.len());
            let mut next = 0;
            dirs.retain(|dir| {
                let live = !dir.is_deleted();
                slots.push(next);
                next += u32::from(live);
                live
            });
            for file in &mut files {
                file.parent_dir_index = slots[file.parent_dir_index as usize];
            }
        }

        Some(LayerSnapshot {
            label: None,
            store,
            files,
            dirs,
            layout,
        })
    }

    // Rescans rebuild the session from disk and retain imported IDs.
    pub(super) fn adopt_overlays(&mut self, old: &mut FileSync) {
        for id in old.layers.ids().filter(|&id| id != SESSION_LAYER) {
            let Some(snapshot) = old.export_overlay(id, |dir| self.find_dir_index(dir).is_some())
            else {
                continue;
            };
            self.ensure_capacity(snapshot.files.len(), snapshot.dirs.len());
            let added = self.attach_snapshot(id, snapshot, Attach::Adopt);
            debug!(layer = id, added, "Adopted index layer across rescan");
        }
    }

    pub(crate) fn from_snapshot(
        snapshot: LayerSnapshot,
        base_path: &Path,
        git: Option<crate::scm::ScmWorkspace>,
        frecency: Option<&FrecencyTracker>,
        mode: super::FFFMode,
    ) -> Self {
        let shared_base = git.as_ref().and_then(|git| git.shared_base(base_path));
        let LayerSnapshot {
            store,
            mut files,
            dirs,
            layout,
            ..
        } = snapshot;
        let arena = store.as_arena_ptr();

        match layout {
            SnapshotLayout::BasePartitioned => {}
            // Stable: keeps `(dir, name)` order inside each partition.
            SnapshotLayout::Sorted => files.sort_by_key(|f| !is_indexable(f)),
            SnapshotLayout::Unsorted => BACKGROUND_THREAD_POOL.install(|| {
                files.par_sort_unstable_by(|a, b| {
                    (!is_indexable(a)).cmp(&!is_indexable(b)).then_with(|| {
                        COMPARE_BUFS.with_borrow_mut(|bufs| {
                            let [buf_a, buf_b] = &mut **bufs;
                            let pa = a.path.read_to_buf(arena, buf_a);
                            let pb = b.path.read_to_buf(arena, buf_b);
                            dir_name_key(pa, a.path.filename_offset)
                                .cmp(&dir_name_key(pb, b.path.filename_offset))
                        })
                    })
                });
            }),
        }
        let indexable_count = files.partition_point(is_indexable);

        // An in-memory snapshot carries the source worktree's status and ranking.
        let mut name = String::new();
        for file in &mut files {
            file.prepare_for_restore(arena, &mut name);
        }
        for dir in &dirs {
            dir.reset_frecency();
        }
        if let Some(frecency) = frecency {
            let dirs_ref = &dirs;
            BACKGROUND_THREAD_POOL.install(|| {
                files.par_iter_mut().for_each_init(
                    || frecency.reader(),
                    |reader, file| {
                        file.update_frecency_scores(
                            reader,
                            arena,
                            base_path,
                            shared_base.as_deref(),
                            mode,
                        );
                        let score = file.access_frecency_score as i32;
                        if score > 0
                            && let Some(dir) = dirs_ref.get(file.parent_dir_index as usize)
                        {
                            dir.update_frecency_if_larger(score);
                        }
                    },
                );
            });
        }

        let base_count = files.len();
        let base_dirs_count = dirs.len();
        Self {
            files: StableVec::from_vec_with_reserve(files, MAX_OVERFLOW_FILES),
            indexable_count,
            base_count,
            live_count: base_count,
            shadowed_base_files: Vec::new(),
            dirs: StableVec::from_vec_with_reserve(dirs, MAX_OVERFLOW_FILES),
            base_dirs_count,
            live_dirs_count: base_dirs_count,
            layers: LayerStack::new(base_count, base_dirs_count),
            git,
            shared_base,
            bigram_index: None,
            bigram_overlay: None,
            chunked_paths: Some(store),
            ignore_rules: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Attach {
    Import,
    // Re-attaching a layer of the previous index after a rescan.
    Adopt,
}

impl FilePicker {
    /// Overlay layers by id, so the session layer comes first. The base scan
    /// (layer 0) is not included — it is the whole of [`get_files`](Self::get_files)
    /// below `base_count`.
    pub fn layers(&self) -> Vec<LayerInfo> {
        self.sync_data
            .layers
            .info(self.sync_data.files(), self.sync_data.dirs.len())
    }

    /// Files owned by `layer` (0 = base scan), tombstones included. Empty
    /// for unknown ids.
    pub fn files_in_layer(&self, layer: LayerId) -> &[FileItem] {
        let files = self.sync_data.files();
        if layer == 0 {
            return &files[..self.sync_data.base_count];
        }
        match self.sync_data.layers.file_range(layer, files.len()) {
            Some((start, end)) => &files[start..end],
            None => &[],
        }
    }

    /// Dirs owned by `layer` (0 = base scan), tombstones included. Empty for
    /// unknown ids.
    pub fn dirs_in_layer(&self, layer: LayerId) -> &[DirItem] {
        let dirs = &self.sync_data.dirs;
        if layer == 0 {
            return &dirs[..self.sync_data.base_dirs_count];
        }
        match self.sync_data.layers.dir_range(layer, dirs.len()) {
            Some((start, end)) => &dirs[start..end],
            None => &[],
        }
    }

    /// Attaches a read-only snapshot. Existing paths and session deletions take precedence.
    /// Returns [`Error::LayerLimit`] when both snapshot slots are occupied.
    pub fn import_layer(&mut self, snapshot: LayerSnapshot) -> Result<LayerId, Error> {
        self.ensure_index_idle()?;
        let id = self.sync_data.layers.free_id().ok_or(Error::LayerLimit)?;
        self.reserve_index(snapshot.files.len(), snapshot.dirs.len())?;
        let added = self.sync_data.attach_snapshot(id, snapshot, Attach::Import);
        info!(layer = id, added, "Imported index layer");

        Ok(id)
    }

    pub(crate) fn finish_adopted_binary_classification(&mut self) {
        let sync = &mut self.sync_data;
        let arena = sync.arena_base_ptr();
        let mut buf = [0; PATH_BUF_SIZE];
        for index in std::mem::take(&mut sync.shadowed_base_files) {
            let base = &sync.files[index];
            let binary = base.is_binary();
            let path = base.path.read_to_buf(arena, &mut buf);
            if let Some(slot) = sync.find_relative_path_index(path)
                && let Some(file) = sync.files.get_mut(slot)
                && file.pending_binary()
            {
                file.set_pending_binary(false);
                file.set_binary(binary);
            }
        }
    }

    pub(crate) fn has_adopted_binary_classification(&self) -> bool {
        !self.sync_data.shadowed_base_files.is_empty()
    }

    /// Opens a searchable snapshot without a directory walk, watcher, or background content index.
    pub fn new_from_snapshot(
        shared: crate::SharedFilePicker,
        frecency: &crate::SharedFrecency,
        options: super::FilePickerOptions,
        snapshot: LayerSnapshot,
    ) -> Result<(), Error> {
        let mut picker = Self::with_scm_pause(
            super::FilePickerOptions {
                watch: false,
                enable_mmap_cache: false,
                enable_content_indexing: false,
                ..options
            },
            Default::default(),
            shared.git_status_pause_flag(),
        )?;
        if !picker.base_path().is_dir() {
            return Err(Error::InvalidPath(picker.base_path().to_owned()));
        }
        let file_count = snapshot.file_count();
        picker.import_base(snapshot, frecency.read()?.as_ref())?;
        picker
            .scanned_files_count
            .store(file_count, Ordering::Relaxed);
        shared.rebase_watches(picker.base_path());
        *shared.write()? = Some(picker);
        Ok(())
    }

    /// Replaces the base scan with `snapshot`, keeping explicit overlay layers.
    /// Frecency is applied when a tracker is given; git status stays unset
    /// until the next status refresh. A snapshot contains root-relative names
    /// and metadata. When reusing it in another worktree, the caller checks
    /// that its file set and ignore policy match or applies the worktree's changes.
    pub fn import_base(
        &mut self,
        snapshot: LayerSnapshot,
        frecency: Option<&FrecencyTracker>,
    ) -> Result<(), Error> {
        self.ensure_index_idle()?;

        let started = std::time::Instant::now();
        let mut sync = FileSync::from_snapshot(
            snapshot,
            &self.base_path,
            FileSync::discover_scm(
                self.scm_backend,
                &self.base_path,
                self.ignore_options.disable_git,
            ),
            frecency,
            self.mode,
        );
        sync.ignore_rules = self.ignore_rules();
        let file_count = sync.files.len();
        self.commit_new_sync(sync);

        if !self.has_explicit_cache_budget {
            self.cache_budget = Arc::new(ContentCacheBudget::new_for_repo(file_count));
        }
        info!(file_count, elapsed = ?started.elapsed(), "Imported base index");

        Ok(())
    }

    /// Copies the live files of `layer` (0 = base scan) into a snapshot that
    /// can be saved with [`LayerSnapshot::save`]. `None` for unknown ids or
    /// when the base has not been scanned yet.
    pub fn export_layer(&self, layer: LayerId) -> Option<LayerSnapshot> {
        self.sync_data.export_layer(layer)
    }

    /// `export_layer` + [`LayerSnapshot::save`]; returns bytes written.
    pub fn save_layer(&self, layer: LayerId, path: impl AsRef<Path>) -> Result<u64, Error> {
        let snapshot = self
            .export_layer(layer)
            .ok_or(Error::LayerFormat("no such layer"))?;
        snapshot.save(path)
    }

    fn reserve_index(&mut self, files: usize, dirs: usize) -> Result<(), Error> {
        self.ensure_index_idle()?;
        if self.sync_data.ensure_capacity(files, dirs) {
            self.cache_budget.reset();
        }

        Ok(())
    }

    // Layer mutations are refused while a scan or post-scan indexing owns the tables.
    fn ensure_index_idle(&self) -> Result<(), Error> {
        if self.is_scan_active()
            || self
                .signals
                .post_scan_indexing_active
                .load(Ordering::Acquire)
        {
            return Err(Error::IndexBusy);
        }

        Ok(())
    }
}

fn pack_paths(
    files: &mut [FileItem],
    dirs: &mut [DirItem],
    arenas: LayerArenas,
) -> ChunkedPathStoreBuilder {
    let mut builder = ChunkedPathStoreBuilder::new(files.len());
    let mut buf = [0; PATH_BUF_SIZE];
    for file in files {
        let path = file.path.read_to_buf(arenas.get(file.layer_id()), &mut buf);
        file.path = builder.add_file_immediate(path, file.path.filename_offset);
    }
    for dir in dirs {
        let path = dir.path.read_to_buf(arenas.get(dir.layer_id()), &mut buf);
        dir.path = builder.add_dir_immediate(path);
    }
    builder
}

fn sort_paths(files: &mut [FileItem], arena: ArenaPtr) {
    let (mut a, mut b) = ([0; PATH_BUF_SIZE], [0; PATH_BUF_SIZE]);
    files.sort_unstable_by(|left, right| {
        let lhs = left.path.read_to_buf(arena, &mut a);
        let rhs = right.path.read_to_buf(arena, &mut b);
        dir_name_key(lhs, left.path.filename_offset)
            .cmp(&dir_name_key(rhs, right.path.filename_offset))
    });
}

thread_local! {
    // Heap-backed scratch for parallel path comparisons: zeroing two 4 KiB
    // stack buffers per compare dominated the sort.
    static COMPARE_BUFS: RefCell<Box<[[u8; PATH_BUF_SIZE]; 2]>> =
        RefCell::new(Box::new([[0; PATH_BUF_SIZE]; 2]));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_picker::FilePickerOptions;
    use crate::index::snapshot::tests::snapshot;

    fn scanned(root: &Path) -> FilePicker {
        std::fs::write(root.join("scanned.rs"), "").unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.to_string_lossy().into_owned(),
            watch: false,
            enable_home_dir_scanning: true,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        picker
    }

    #[test]
    fn a_watcher_file_gets_a_parent_after_explicit_paths_fill_the_dir_table() {
        let tmp = tempfile::tempdir().unwrap();
        let mut picker = scanned(tmp.path());
        let free = picker.sync_data.dirs.capacity() - picker.sync_data.dirs.len();
        // Room for the files, so only the dir table runs out.
        picker
            .sync_data
            .ensure_capacity(free + MAX_OVERFLOW_FILES, 0);
        for i in 0..free {
            picker.sync_data.find_or_add_dir(&format!("v{i}/")).unwrap();
        }
        assert_eq!(
            picker.sync_data.dirs.len(),
            picker.sync_data.dirs.capacity()
        );

        let created = tmp.path().join("new/real.rs");
        std::fs::create_dir_all(created.parent().unwrap()).unwrap();
        std::fs::write(&created, "").unwrap();
        assert!(picker.add_new_file(&created).is_some());
        let session = picker.export_layer(SESSION_LAYER).unwrap();
        assert_eq!(session.files.len(), 1);
    }

    #[test]
    fn growing_only_the_dir_table_keeps_the_cache_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let mut picker = scanned(tmp.path());
        picker.cache_budget.cached_count.store(1, Ordering::Relaxed);

        let sync = &picker.sync_data;
        let free_dirs = sync.dirs.capacity() - sync.dirs.len();
        picker.reserve_index(0, free_dirs + 1).unwrap();
        assert!(picker.sync_data.dirs.capacity() > free_dirs);
        assert_eq!(picker.cache_budget.cached_count.load(Ordering::Relaxed), 1);

        let sync = &picker.sync_data;
        let free_files = sync.files.capacity() - sync.files.len();
        picker.reserve_index(free_files + 1, 0).unwrap();
        assert_eq!(picker.cache_budget.cached_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn importing_a_base_or_overlay_drops_source_status_and_ranking() {
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/unique.rs"), "").unwrap();
        let mut snapshot = scanned(source.path()).export_layer(0).unwrap();
        for dir in &snapshot.dirs {
            dir.update_frecency_if_larger(11);
        }
        for file in &mut snapshot.files {
            file.git_status = Some(crate::git::Status::WT_MODIFIED);
            file.git_recency_score = 5;
            file.access_frecency_score = 7;
            file.modification_frecency_score = 3;
        }

        for as_base in [false, true] {
            let mut picker = scanned(target.path());
            let layer = if as_base {
                picker.import_base(snapshot.clone(), None).unwrap();
                0
            } else {
                picker.import_layer(snapshot.clone()).unwrap()
            };
            let file = picker
                .get_file_by_path(target.path().join("src/unique.rs"))
                .unwrap();
            assert_eq!(file.layer_id(), layer);
            assert_eq!(file.git_status, None);
            assert_eq!(
                (
                    file.git_recency_score,
                    file.access_frecency_score,
                    file.modification_frecency_score
                ),
                (0, 0, 0)
            );
            let parent = &picker.get_dirs()[file.parent_dir_index as usize];
            assert_eq!(parent.max_access_frecency(), 0);
        }
    }

    #[test]
    fn adopting_a_layer_across_a_rescan_keeps_its_arena() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("scanned.rs"), "").unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: tmp.path().to_string_lossy().into_owned(),
            watch: false,
            enable_home_dir_scanning: true,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        // A root-level entry makes the layer's only dir foreign (it lives in the base arena).
        let kept = picker.import_layer(snapshot(&["virtual.rs"])).unwrap();
        let before = picker.sync_data.layer_arenas().get(kept).as_ptr();

        picker.collect_files().unwrap();

        assert_eq!(picker.sync_data.layer_arenas().get(kept).as_ptr(), before);
        assert_eq!(picker.files_in_layer(kept).len(), 1);
    }

    #[test]
    fn import_is_refused_during_post_scan_indexing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: tmp.path().to_string_lossy().into_owned(),
            watch: false,
            enable_home_dir_scanning: true,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        picker
            .signals
            .post_scan_indexing_active
            .store(true, Ordering::Release);
        assert!(matches!(
            picker.import_layer(snapshot(&["virtual.rs"])),
            Err(Error::IndexBusy)
        ));
        picker
            .signals
            .post_scan_indexing_active
            .store(false, Ordering::Release);
        assert_eq!(
            picker.import_layer(snapshot(&["virtual.rs"])).unwrap(),
            SESSION_LAYER + 1
        );
    }
}
