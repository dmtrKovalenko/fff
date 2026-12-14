use smallvec::SmallVec;
use std::sync::Arc;

use crate::constants::MAX_OVERFLOW_FILES;
use crate::index::path_index::PathIndex;
use crate::simd_path::{ArenaPtr, ChunkedPathStore, ChunkedPathStoreBuilder};

/// Index of an arena layer. `0` is the base scan, `1..` are overlays.
pub type LayerId = u8;

const LAYER_ID_MASK: u8 = 0b11;

/// Base scan plus three overlays.
pub const MAX_INDEX_LAYERS: usize = LAYER_ID_MASK as usize + 1;

/// How many overlays can exist on top of the base scan, the session layer included.
pub const MAX_OVERLAY_LAYERS: usize = MAX_INDEX_LAYERS - 1;

/// Overlay that collects every file the watcher added since the last scan.
pub const SESSION_LAYER: LayerId = 1;

/// Label given to [`SESSION_LAYER`] when the stack is created.
pub const SESSION_LAYER_LABEL: &str = "session";

pub(crate) const LAYER_SHIFT: u8 = 2;
pub(crate) const LAYER_MASK: u8 = LAYER_ID_MASK << LAYER_SHIFT;

/// Arena pointer per layer, resolved once per search and copied into workers.
#[derive(Clone, Copy, Debug)]
pub struct LayerArenas {
    ptrs: [ArenaPtr; MAX_INDEX_LAYERS],
}

impl LayerArenas {
    /// Every layer resolves to the same arena. Used when a slice is known to
    /// hold items of a single layer.
    #[inline]
    pub fn uniform(arena: ArenaPtr) -> Self {
        Self {
            ptrs: [arena; MAX_INDEX_LAYERS],
        }
    }

    #[inline]
    pub fn base(&self) -> ArenaPtr {
        self.ptrs[0]
    }

    #[inline]
    pub fn get(&self, layer: LayerId) -> ArenaPtr {
        self.ptrs[(layer & LAYER_ID_MASK) as usize]
    }
}

/// `(files_start, files_end, layer_id, arena)` for every overlay in storage order.
pub type LayerRanges = SmallVec<[(usize, usize, LayerId, ArenaPtr); MAX_OVERLAY_LAYERS]>;

/// Public snapshot of one layer, returned by `FilePicker::layers`.
#[derive(Debug, Clone)]
pub struct LayerInfo {
    pub id: LayerId,
    pub label: Option<String>,
    /// Index slots owned by the layer, tombstones included.
    pub file_count: usize,
    pub live_file_count: usize,
    pub dir_count: usize,
    pub arena_bytes: usize,
}

#[derive(Clone)]
struct IndexLayer {
    id: LayerId,
    label: Option<Box<str>>,
    // First `files` / `dirs` index owned by this layer.
    files_start: usize,
    indexable_count: usize,
    dirs_start: usize,
    sealed: Option<Arc<ChunkedPathStore>>,
    dir_index: PathIndex,
}

#[derive(Clone)]
pub(crate) struct LayerStack {
    layers: Vec<IndexLayer>,
    session: Option<ChunkedPathStoreBuilder>,
    session_index: PathIndex,
}

impl LayerStack {
    pub fn new(files_start: usize, dirs_start: usize) -> Self {
        let mut layers = Vec::with_capacity(MAX_OVERLAY_LAYERS);
        layers.push(IndexLayer {
            id: SESSION_LAYER,
            label: Some(SESSION_LAYER_LABEL.into()),
            files_start,
            dirs_start,
            indexable_count: 0,
            sealed: None,
            dir_index: PathIndex::default(),
        });

        Self {
            layers,
            session: None,
            session_index: PathIndex::default(),
        }
    }

    #[inline]
    pub fn arenas(&self, base: ArenaPtr) -> LayerArenas {
        let mut arenas = LayerArenas::uniform(ArenaPtr::null());
        arenas.ptrs[0] = base;
        for layer in &self.layers {
            arenas.ptrs[layer.id as usize] = self.arena(layer);
        }

        arenas
    }

    fn arena(&self, layer: &IndexLayer) -> ArenaPtr {
        layer
            .sealed
            .as_ref()
            .map_or_else(|| self.top_arena(), |store| store.as_arena_ptr())
    }

    pub fn top_arena(&self) -> ArenaPtr {
        self.session
            .as_ref()
            .map_or_else(ArenaPtr::null, ChunkedPathStoreBuilder::as_arena_ptr)
    }

    pub fn session(&self) -> Option<&ChunkedPathStoreBuilder> {
        self.session.as_ref()
    }

    pub fn session_mut(&mut self) -> &mut ChunkedPathStoreBuilder {
        self.session
            .get_or_insert_with(|| ChunkedPathStoreBuilder::new(MAX_OVERFLOW_FILES))
    }

    pub fn free_id(&self) -> Option<LayerId> {
        (self.layers.len() < MAX_OVERLAY_LAYERS).then_some(self.layers.len() as LayerId + 1)
    }

    pub fn ids(&self) -> impl Iterator<Item = LayerId> + '_ {
        self.layers.iter().map(|l| l.id)
    }

    pub fn insert_sealed(
        &mut self,
        id: LayerId,
        label: Option<Box<str>>,
        store: Arc<ChunkedPathStore>,
    ) {
        debug_assert_eq!(self.free_id(), Some(id));
        let at = self.layers.len() - 1;
        let next = &self.layers[at];
        let layer = IndexLayer {
            id,
            label,
            files_start: next.files_start,
            dirs_start: next.dirs_start,
            indexable_count: 0,
            sealed: Some(store),
            dir_index: PathIndex::default(),
        };
        self.layers.insert(at, layer);
    }

    pub fn indexable_count(&self, id: LayerId) -> usize {
        self.layers[self.index_of(id).unwrap()].indexable_count
    }

    pub fn finish_import(&mut self, files: usize, dirs: usize, indexable_count: usize) {
        let [layer, session] = self.layers.last_chunk_mut().unwrap();
        layer.indexable_count = indexable_count;
        session.files_start += files;
        session.dirs_start += dirs;
    }

    pub fn session_index(&self) -> &PathIndex {
        &self.session_index
    }

    // `(start, end, index)` per overlay dir range.
    pub fn dir_lookup_ranges(
        &self,
        dirs_len: usize,
    ) -> impl Iterator<Item = (usize, usize, &PathIndex)> + '_ {
        (0..self.layers.len()).map(move |i| {
            let (start, end) = self.range_at(i, dirs_len, |l| l.dirs_start);
            (start, end, &self.layers[i].dir_index)
        })
    }

    // `files_len` closes the range of the session layer.
    pub fn file_ranges(&self, files_len: usize) -> LayerRanges {
        let mut ranges = LayerRanges::new();
        for (i, layer) in self.layers.iter().enumerate() {
            let (start, end) = self.range_at(i, files_len, |l| l.files_start);
            ranges.push((start, end, layer.id, self.arena(layer)));
        }

        ranges
    }

    pub fn file_range(&self, id: LayerId, files_len: usize) -> Option<(usize, usize)> {
        let idx = self.index_of(id)?;
        Some(self.range_at(idx, files_len, |l| l.files_start))
    }

    pub fn dir_range(&self, id: LayerId, dirs_len: usize) -> Option<(usize, usize)> {
        let idx = self.index_of(id)?;
        Some(self.range_at(idx, dirs_len, |l| l.dirs_start))
    }

    fn range_at(
        &self,
        idx: usize,
        len: usize,
        start_of: fn(&IndexLayer) -> usize,
    ) -> (usize, usize) {
        let end = self.layers.get(idx + 1).map_or(len, start_of).min(len);
        (start_of(&self.layers[idx]).min(end), end)
    }

    pub fn label(&self, id: LayerId) -> Option<Box<str>> {
        self.index_of(id)
            .and_then(|idx| self.layers[idx].label.clone())
    }

    pub fn sealed(&self, id: LayerId) -> Option<&Arc<ChunkedPathStore>> {
        self.layers[self.index_of(id)?].sealed.as_ref()
    }

    fn arena_bytes(&self, layer: &IndexLayer) -> usize {
        if let Some(store) = &layer.sealed {
            return store.arena_bytes();
        }
        self.session
            .as_ref()
            .map_or(0, ChunkedPathStoreBuilder::heap_bytes)
    }

    pub fn overlay_arena_bytes(&self) -> usize {
        self.layers.iter().map(|l| self.arena_bytes(l)).sum()
    }

    pub fn info(&self, files: &[crate::types::FileItem], dirs_len: usize) -> Vec<LayerInfo> {
        let files_len = files.len();
        let mut info: Vec<LayerInfo> = self
            .layers
            .iter()
            .map(|layer| {
                let (start, end) = self.file_range(layer.id, files_len).unwrap_or((0, 0));
                let (dir_start, dir_end) = self.dir_range(layer.id, dirs_len).unwrap_or((0, 0));

                LayerInfo {
                    id: layer.id,
                    label: layer.label.as_ref().map(|l| l.to_string()),
                    file_count: end - start,
                    live_file_count: files[start..end].iter().filter(|f| !f.is_deleted()).count(),
                    dir_count: dir_end - dir_start,
                    arena_bytes: self.arena_bytes(layer),
                }
            })
            .collect();
        info.sort_unstable_by_key(|layer| layer.id);

        info
    }

    #[inline]
    fn index_of(&self, id: LayerId) -> Option<usize> {
        self.layers.iter().position(|l| l.id == id)
    }
}

impl std::fmt::Debug for LayerStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerStack")
            .field("count", &self.layers.len())
            .field("overlay_arena_bytes", &self.overlay_arena_bytes())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_lookup_uses_only_layer_bits() {
        let slots = [0u8; MAX_INDEX_LAYERS];
        let arenas = LayerArenas {
            ptrs: std::array::from_fn(|i| ArenaPtr::new(&slots[i], std::ptr::null())),
        };
        for id in 0..=u8::MAX {
            assert_eq!(
                arenas.get(id).as_ptr(),
                std::ptr::from_ref(&slots[id as usize % MAX_INDEX_LAYERS])
            );
        }
    }
}
