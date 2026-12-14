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
    /// Shared override bytes count once, against the open explicit ID or otherwise the session.
    pub arena_bytes: usize,
    /// `true` for the session layer and the layer `create_layer` opened last.
    pub is_open: bool,
}

#[derive(Clone)]
struct IndexLayer {
    id: LayerId,
    label: Option<Box<str>>,
    // First `files` / `dirs` index owned by this layer.
    files_start: usize,
    dirs_start: usize,
    sealed: Option<Arc<ChunkedPathStore>>,
    // Files sorted by `(dir, name)`, so lookups can binary search. Unsorted
    // layers are looked up through `index`.
    sorted: bool,
    index: PathIndex,
    dir_index: PathIndex,
}

// The session and current explicit ID share a single mutable path store.
#[derive(Clone)]
pub(crate) struct LayerStack {
    layers: Vec<IndexLayer>,
    overrides: Option<ChunkedPathStoreBuilder>,
}

impl LayerStack {
    pub fn new(files_start: usize, dirs_start: usize) -> Self {
        let mut layers = Vec::with_capacity(MAX_OVERLAY_LAYERS);
        layers.push(IndexLayer {
            id: SESSION_LAYER,
            label: Some(SESSION_LAYER_LABEL.into()),
            files_start,
            dirs_start,
            sealed: None,
            sorted: false,
            index: PathIndex::default(),
            dir_index: PathIndex::default(),
        });

        Self {
            layers,
            overrides: None,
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
        self.overrides
            .as_ref()
            .map_or_else(ArenaPtr::null, ChunkedPathStoreBuilder::as_arena_ptr)
    }

    pub fn builder(&mut self, id: LayerId) -> Option<&mut ChunkedPathStoreBuilder> {
        let layer = self.layer_mut(id)?;
        if layer.sealed.is_some() {
            return None;
        }
        layer.sorted = false;
        Some(
            self.overrides
                .get_or_insert_with(|| ChunkedPathStoreBuilder::new(MAX_OVERFLOW_FILES)),
        )
    }

    // Newest layer opened by `create_layer` that still accepts paths.
    pub fn open_layer(&self) -> Option<LayerId> {
        self.layers
            .iter()
            .rev()
            .find(|l| l.id != SESSION_LAYER && l.sealed.is_none())
            .map(|l| l.id)
    }

    pub fn free_id(&self) -> Option<LayerId> {
        (SESSION_LAYER + 1..=MAX_OVERLAY_LAYERS as LayerId).find(|&id| self.index_of(id).is_none())
    }

    pub fn ids(&self) -> impl Iterator<Item = LayerId> + '_ {
        self.layers.iter().map(|l| l.id)
    }

    pub fn insert_open(&mut self, id: LayerId, label: Option<&str>) {
        self.insert(id, label.map(Box::from), None, false);
    }

    // The caller sorts the inserted range before any lookup reaches it when
    // `sorted` is true.
    pub fn insert_sealed(
        &mut self,
        id: LayerId,
        label: Option<Box<str>>,
        store: Arc<ChunkedPathStore>,
        sorted: bool,
    ) {
        self.insert(id, label, Some(store), sorted);
    }

    // New layers start empty below the open layer, or below the session layer
    // when none is open.
    fn insert(
        &mut self,
        id: LayerId,
        label: Option<Box<str>>,
        sealed: Option<Arc<ChunkedPathStore>>,
        sorted: bool,
    ) {
        debug_assert!(id != SESSION_LAYER && self.index_of(id).is_none());
        let at = self
            .layers
            .iter()
            .position(|l| l.id != SESSION_LAYER && l.sealed.is_none())
            .unwrap_or(self.layers.len() - 1);
        let next = &self.layers[at];
        let layer = IndexLayer {
            id,
            label,
            files_start: next.files_start,
            dirs_start: next.dirs_start,
            sealed,
            sorted,
            index: PathIndex::default(),
            dir_index: PathIndex::default(),
        };
        self.layers.insert(at, layer);
    }

    // Moves every layer above `id` after slots were inserted at the end of it.
    pub fn shift_above(&mut self, id: LayerId, files: usize, dirs: usize) {
        let Some(at) = self.index_of(id) else {
            return;
        };
        for layer in &mut self.layers[at + 1..] {
            layer.files_start += files;
            layer.dirs_start += dirs;
        }
    }

    // `(start, end, arena, sorted, index)` per overlay for point lookups.
    pub fn lookup_ranges(
        &self,
        files_len: usize,
    ) -> impl Iterator<Item = (usize, usize, ArenaPtr, bool, &PathIndex)> + '_ {
        self.file_ranges(files_len)
            .into_iter()
            .zip(self.layers.iter())
            .map(|((start, end, _, arena), layer)| (start, end, arena, layer.sorted, &layer.index))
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

    pub fn seal(&mut self, id: LayerId, store: ChunkedPathStore) {
        debug_assert_eq!(self.open_layer(), Some(id));
        self.layer_mut(id).unwrap().sealed = Some(Arc::new(store));
    }

    pub fn replace_overrides(&mut self, builder: ChunkedPathStoreBuilder) {
        self.overrides = Some(builder);
    }

    pub fn take_overrides(&mut self) -> Option<ChunkedPathStoreBuilder> {
        self.overrides.take()
    }

    pub fn restore_open(
        &mut self,
        id: LayerId,
        label: Option<Box<str>>,
        store: Arc<ChunkedPathStore>,
    ) {
        assert!(self.overrides.is_none());
        self.overrides = Some(ChunkedPathStoreBuilder::from_store(Arc::unwrap_or_clone(
            store,
        )));
        self.insert(id, label, None, false);
    }

    pub fn set_sorted(&mut self, id: LayerId, sorted: bool) {
        if let Some(layer) = self.layer_mut(id) {
            layer.sorted = sorted;
            layer.index.reset();
        }
    }

    pub fn is_sorted(&self, id: LayerId) -> bool {
        self.index_of(id).is_some_and(|idx| self.layers[idx].sorted)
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
        // Count the shared allocation once, against the active explicit ID if present.
        if layer.id == SESSION_LAYER && self.open_layer().is_some() {
            return 0;
        }
        self.overrides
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
                    is_open: layer.sealed.is_none(),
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

    #[inline]
    fn layer_mut(&mut self, id: LayerId) -> Option<&mut IndexLayer> {
        self.layers.iter_mut().find(|l| l.id == id)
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
    fn starts_with_the_session_layer_open() {
        let stack = LayerStack::new(10, 3);

        assert_eq!(stack.ids().collect::<Vec<_>>(), [SESSION_LAYER]);
        assert_eq!(stack.open_layer(), None);
        assert_eq!(stack.free_id(), Some(SESSION_LAYER + 1));
        assert_eq!(stack.overlay_arena_bytes(), 0);
    }

    #[test]
    fn untouched_layer_allocates_no_arena() {
        let mut stack = LayerStack::new(0, 0);
        stack.insert_open(2, None);

        assert_eq!(stack.overlay_arena_bytes(), 0);
        assert!(stack.arenas(ArenaPtr::null()).get(2).as_ptr().is_null());
    }

    #[test]
    fn sealing_keeps_the_arena_addressable() {
        let mut stack = LayerStack::new(0, 0);
        stack.insert_open(2, None);
        stack.builder(2).unwrap().add_dir_immediate("src/");
        let bytes_open = stack.overlay_arena_bytes();

        let store = stack.take_overrides().unwrap().finish();
        stack.seal(2, store);

        assert!(bytes_open > 0);
        assert_eq!(stack.overlay_arena_bytes(), bytes_open);
        assert!(!stack.arenas(ArenaPtr::null()).get(2).as_ptr().is_null());
        assert!(stack.builder(2).is_none());
        assert_eq!(stack.open_layer(), None);
    }

    #[test]
    fn session_and_explicit_id_share_the_override_arena() {
        let mut stack = LayerStack::new(0, 0);
        let src = stack
            .builder(SESSION_LAYER)
            .unwrap()
            .add_dir_immediate("src/");
        stack.insert_open(2, Some("second"));
        let docs = stack.builder(2).unwrap().add_dir_immediate("docs/");

        let base = [0u8; 16];
        let arenas = stack.arenas(ArenaPtr::new(base.as_ptr(), std::ptr::null()));
        assert_eq!(arenas.base().as_ptr(), base.as_ptr());
        let session = arenas.get(SESSION_LAYER);
        assert!(!session.as_ptr().is_null());
        assert_eq!(session.as_ptr(), arenas.get(2).as_ptr());
        assert!(src.equals(session, "src/"));
        assert!(docs.equals(arenas.get(2), "docs/"));
        assert_eq!(
            stack.overlay_arena_bytes(),
            stack.overrides.as_ref().unwrap().heap_bytes()
        );
    }

    #[test]
    fn new_layers_go_below_the_session_layer() {
        let mut stack = LayerStack::new(100, 10);
        stack.insert_open(2, None);
        stack.shift_above(2, 4, 1);

        let ranges = stack.file_ranges(110);
        assert_eq!(ranges.len(), 2);
        assert_eq!((ranges[0].0, ranges[0].1, ranges[0].2), (100, 104, 2));
        assert_eq!(
            (ranges[1].0, ranges[1].1, ranges[1].2),
            (104, 110, SESSION_LAYER)
        );
        assert_eq!(stack.dir_range(SESSION_LAYER, 12), Some((11, 12)));
    }

    #[test]
    fn sealed_layers_go_below_the_open_layer() {
        let mut stack = LayerStack::new(100, 10);
        stack.insert_open(2, None);
        stack.shift_above(2, 4, 1);
        stack.insert_sealed(3, None, Arc::new(ChunkedPathStore::empty()), true);
        stack.shift_above(3, 2, 0);

        assert_eq!(stack.ids().collect::<Vec<_>>(), [3, 2, SESSION_LAYER]);
        assert_eq!(stack.file_range(3, 110), Some((100, 102)));
        assert_eq!(stack.file_range(2, 110), Some((102, 106)));
        assert_eq!(stack.dir_range(2, 12), Some((10, 11)));
        assert_eq!(stack.open_layer(), Some(2));
    }

    #[test]
    fn ranges_stay_in_bounds_when_the_index_is_shorter_than_a_layer_start() {
        let mut stack = LayerStack::new(100, 10);
        stack.insert_open(2, None);
        stack.shift_above(2, 4, 1);

        // A rescan can shrink the index below a recorded layer start.
        let ranges = stack.file_ranges(100);
        assert!(
            ranges
                .iter()
                .all(|&(start, end, ..)| start <= end && end <= 100)
        );
        assert_eq!(stack.file_range(SESSION_LAYER, 100), Some((100, 100)));
    }

    #[test]
    fn ids_are_never_reused_while_their_layer_exists() {
        let mut stack = LayerStack::new(0, 0);
        let mut ids = Vec::new();
        while let Some(id) = stack.free_id() {
            // `create_layer` seals the open layer first.
            if let Some(open) = stack.open_layer() {
                stack.seal(open, ChunkedPathStore::empty());
            }
            stack.insert_open(id, None);
            ids.push(id);
        }

        assert_eq!(ids.len(), MAX_OVERLAY_LAYERS - 1);
        assert_eq!(ids, (2..=MAX_OVERLAY_LAYERS as LayerId).collect::<Vec<_>>());
        assert_eq!(stack.ids().last(), Some(SESSION_LAYER));
        assert_eq!(stack.open_layer(), ids.last().copied());
    }

    #[test]
    fn info_lists_layers_by_id() {
        let mut stack = LayerStack::new(0, 0);
        stack.insert_open(2, Some("second"));
        stack.insert_sealed(
            3,
            Some("third".into()),
            Arc::new(ChunkedPathStore::empty()),
            true,
        );

        let info = stack.info(&[], 0);
        let ids: Vec<_> = info.iter().map(|l| l.id).collect();
        assert_eq!(ids, [1, 2, 3]);
        let open: Vec<_> = info.iter().map(|l| l.is_open).collect();
        assert_eq!(open, [true, true, false]);
    }

    #[test]
    fn unknown_layer_ids_have_no_range() {
        let stack = LayerStack::new(0, 0);

        assert_eq!(stack.file_range(0, 10), None);
        assert_eq!(stack.dir_range(0, 10), None);
        assert_eq!(stack.file_range(7, 10), None);
    }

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
