use memmap2::Mmap;
use sharded_slab::{Config, Entry, Slab};
use std::sync::{
    LazyLock,
    atomic::{AtomicU32, Ordering},
};

pub(crate) struct Keys;

impl Config for Keys {
    // Leave space for the thread ID and generation within a 32-bit handle.
    const RESERVED_BITS: usize = usize::BITS as usize - 32;
    const INITIAL_PAGE_SIZE: usize = 8;
    const MAX_PAGES: usize = 12;
}

static MAPS: LazyLock<Slab<Mmap, Keys>> = LazyLock::new(Slab::new_with_config::<Keys>);
const EMPTY: u32 = u32::MAX;
pub(crate) type Cached = Entry<'static, Mmap, Keys>;

#[derive(Debug)]
pub(super) struct Handle(AtomicU32);

impl Handle {
    pub(super) fn empty() -> Self {
        Self(AtomicU32::new(EMPTY))
    }

    pub(super) fn get(&self) -> Option<Cached> {
        let key = self.0.load(Ordering::Acquire);
        if key == EMPTY {
            return None;
        }
        MAPS.get(key as usize)
    }

    pub(super) fn install(&self, map: Mmap) -> bool {
        let Some(key) = MAPS.insert(map) else {
            return false;
        };
        if key >= EMPTY as usize
            || self
                .0
                .compare_exchange(EMPTY, key as u32, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            MAPS.remove(key);
            return false;
        }
        true
    }

    pub(super) fn clear(&mut self) -> bool {
        let key = std::mem::replace(self.0.get_mut(), EMPTY);
        key != EMPTY && MAPS.remove(key as usize)
    }
}
