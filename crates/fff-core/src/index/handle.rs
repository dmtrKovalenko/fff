#![forbid(unsafe_code)]

use crate::simd_path::{ArenaView, ChunkedPathStore, ChunkedString};
use ahash::AHashMap;
use parking_lot::RwLock;
use std::sync::{Arc, LazyLock, OnceLock};

// Public arena handles are Copy. Never reuse an ID after its index is gone.
static STORES: LazyLock<RwLock<Stores>> = LazyLock::new(RwLock::default);

#[derive(Default)]
struct Stores {
    next: u64,
    active: AHashMap<u64, Arc<ChunkedPathStore>>,
}

#[derive(Clone, Copy, Debug)]
pub struct ArenaPtr(u64);

impl ArenaPtr {
    pub fn null() -> Self {
        Self(0)
    }

    pub fn as_ptr(self) -> *const u8 {
        self.store()
            .map_or(std::ptr::null(), |s| s.as_arena_ptr().as_ptr())
    }

    fn store(self) -> Option<Arc<ChunkedPathStore>> {
        STORES.read().active.get(&self.0).cloned()
    }

    pub(crate) fn read<T>(self, path: &ChunkedString, f: impl FnOnce(ArenaView<'_>) -> T) -> T {
        // A caller can pair a saved file with a different, still-live index.
        let store = self.store();
        let view = store.as_ref().and_then(|s| {
            let mut buf = smallvec::SmallVec::<[u8; 256]>::from_elem(0, usize::from(path.byte_len));
            let text = path.checked_str(s.chunks(), s.indices(), &mut buf)?;
            text.is_char_boundary(path.filename_offset as usize)
                .then(|| s.as_arena_ptr())
        });
        f(view.unwrap_or_else(ArenaView::null))
    }
}

#[derive(Default)]
pub(crate) struct Registration(OnceLock<ArenaPtr>);

impl Registration {
    pub(crate) fn handle(&self, create: impl FnOnce() -> Arc<ChunkedPathStore>) -> ArenaPtr {
        *self.0.get_or_init(|| {
            let store = create();
            let mut stores = STORES.write();
            let id = stores.next.checked_add(1).expect("arena IDs exhausted");
            stores.next = id;
            stores.active.insert(id, store);
            ArenaPtr(id)
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(handle) = self.0.get() {
            // Release the mapping outside the registry lock.
            let store = STORES.write().active.remove(&handle.0);
            drop(store);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{FFFStringStorage, FilePicker, FilePickerOptions, LayerArenas};

    #[test]
    fn copied_handles_expire_when_an_index_is_replaced_or_dropped() {
        struct Stored {
            layers: LayerArenas,
        }
        fn layers(picker: &FilePicker) -> LayerArenas {
            LayerArenas::uniform(picker.base_arena())
        }

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("note.txt"), "text").unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.path().to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let stored = Stored {
            layers: layers(&picker),
        };
        let first = stored.layers;
        let (handle, file) = picker.get_file_mut(0).unwrap();
        assert_eq!(first.get(0x82).as_ptr(), handle.as_ptr());
        let file = file.clone();
        assert_eq!(file.relative_path(stored.layers.base()), "note.txt");
        picker.collect_files().unwrap();
        assert!(first.base().as_ptr().is_null());
        assert!(file.relative_path(handle).is_empty());
        let other = layers(&picker);
        assert_eq!(file.relative_path(other.base()), "note.txt");
        drop(picker);
        assert!(file.relative_path(other.get(0)).is_empty());
    }

    #[test]
    fn saved_files_reject_out_of_bounds_indices_and_invalid_character_boundaries() {
        use crate::simd_path::ChunkedPathStoreBuilder;
        let mut old_store = ChunkedPathStoreBuilder::new(1);
        let mut file = crate::FileItem::new_raw(4, 0, 0, None, false);
        file.set_path(old_store.add_file_immediate("src/a.txt", 4));

        let empty = super::Registration::default();
        let handle = empty.handle(|| super::ChunkedPathStore::empty().into());
        assert!(file.relative_path(handle).is_empty());
        let raw = crate::FileItem::new_raw(128, 0, 0, None, false);
        assert!(raw.dir_str(handle).is_empty());

        let mut replacement = ChunkedPathStoreBuilder::new(1);
        replacement.add_file_immediate("abcé.txt", 0);
        let changed = super::Registration::default();
        let handle = changed.handle(|| replacement.finish().into());
        assert!(file.file_name(handle).is_empty());
        assert!(file.dir_str(handle).is_empty());
    }
}
