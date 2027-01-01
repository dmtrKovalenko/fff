use sharded_slab::{Config, Entry, Slab};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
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

static CONTENTS: LazyLock<Slab<Snapshot, Keys>> = LazyLock::new(Slab::new_with_config::<Keys>);
const EMPTY: u32 = u32::MAX;
pub(crate) type Cached = Entry<'static, Snapshot, Keys>;

pub(crate) struct Snapshot {
    bytes: Box<[u8]>,
    pub(super) stamp: Option<Stamp>,
}

impl std::ops::Deref for Snapshot {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

#[derive(PartialEq)]
pub(super) struct Stamp {
    modified: std::time::SystemTime,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    pub(super) fn new(metadata: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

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
        CONTENTS.get(key as usize)
    }

    pub(super) fn install(
        &self,
        stamp: Option<Stamp>,
        contents: impl FnOnce() -> Box<[u8]>,
    ) -> bool {
        let Some(slot) = CONTENTS.vacant_entry() else {
            return false;
        };
        let key = slot.key();
        if key >= EMPTY as usize {
            return false;
        }
        slot.insert(Snapshot {
            bytes: contents(),
            stamp,
        });
        if self
            .0
            .compare_exchange(EMPTY, key as u32, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            CONTENTS.remove(key);
            return false;
        }
        true
    }

    pub(super) fn clear(&mut self) -> bool {
        let key = std::mem::replace(self.0.get_mut(), EMPTY);
        key != EMPTY && CONTENTS.remove(key as usize)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.clear();
    }
}
