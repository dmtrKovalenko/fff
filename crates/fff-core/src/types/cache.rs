use sharded_slab::{Config, Entry, Slab};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::sync::{
    LazyLock,
    atomic::{AtomicU8, AtomicU32, Ordering},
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

pub(super) enum Storage {
    #[cfg(unix)]
    Lines(crate::grep::CachedLines),
    Owned(Box<[u8]>),
}

pub(crate) struct Snapshot {
    pub(super) bytes: Storage,
    pub(super) stamp: Option<Stamp>,
    absent: AtomicU8,
}

impl Snapshot {
    // Remember a missing byte for subsequent searches, including longer queries as the user types.
    pub(super) fn may_contain(&self, byte: u8) -> bool {
        if byte == 0 {
            return true;
        }
        if self.absent.load(Ordering::Relaxed) == byte {
            return false;
        }
        if memchr::memchr(byte, self).is_some() {
            return true;
        }
        self.absent.store(byte, Ordering::Relaxed);
        false
    }
}

impl std::ops::Deref for Snapshot {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.bytes {
            Storage::Owned(bytes) => bytes,
            #[cfg(unix)]
            Storage::Lines(lines) => lines.bytes(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    #[cfg(not(unix))]
    modified: std::time::SystemTime,
    #[cfg(unix)]
    modified: (i64, i64),
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    #[cfg(target_os = "linux")]
    pub(crate) fn for_file(file: &std::fs::File, size: u64) -> Option<Self> {
        let stat = rustix::fs::fstat(file).ok()?;
        (stat.st_size as u64 == size).then(|| Self::from_stat(&stat))
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn for_file(file: &std::fs::File, size: u64) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        if metadata.len() != size {
            return None;
        }
        Self::new(&metadata)
    }

    pub(super) fn new(metadata: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            #[cfg(not(unix))]
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn from_stat(stat: &rustix::fs::Stat) -> Self {
        Self {
            modified: (stat.st_mtime as _, stat.st_mtime_nsec as _),
            inode: stat.st_ino as _,
            device: stat.st_dev as _,
            changed: (stat.st_ctime as _, stat.st_ctime_nsec as _),
        }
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
        let entry = CONTENTS.get(key as usize)?;
        // A competing search may have replaced this entry before the slot was pinned.
        (self.0.load(Ordering::Acquire) == key).then_some(entry)
    }

    #[cfg(unix)]
    pub(super) fn discard(&self, entry: &Cached) -> Option<u64> {
        let key = entry.key();
        self.0
            .compare_exchange(key as u32, EMPTY, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Self::remove(key)
    }

    #[cfg(unix)]
    pub(super) fn install_lines(&self, stamp: Stamp, lines: crate::grep::CachedLines) -> bool {
        self.insert(Some(stamp), || Storage::Lines(lines))
    }

    pub(super) fn install(
        &self,
        stamp: Option<Stamp>,
        contents: impl FnOnce() -> Box<[u8]>,
    ) -> bool {
        self.insert(stamp, || Storage::Owned(contents()))
    }

    fn insert(&self, stamp: Option<Stamp>, contents: impl FnOnce() -> Storage) -> bool {
        if self.0.load(Ordering::Relaxed) != EMPTY {
            return false;
        }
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
            absent: AtomicU8::new(0),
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

    #[inline]
    pub(super) fn clear(&mut self) -> Option<u64> {
        let key = self.0.get_mut();
        if *key == EMPTY {
            return None;
        }
        Self::remove(std::mem::replace(key, EMPTY) as usize)
    }

    fn remove(key: usize) -> Option<u64> {
        let bytes = CONTENTS.get(key)?.len() as u64;
        CONTENTS.remove(key).then_some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_slot_keys_continue_to_fit_in_a_handle() {
        let mut handle = Handle::empty();
        for byte in 0..=u8::MAX {
            assert!(handle.install(None, || Box::new([byte])));
            assert_eq!(&handle.get().unwrap()[..], &[byte]);
            assert_eq!(handle.clear(), Some(1));
        }
    }

    #[test]
    fn absent_bytes_belong_only_to_the_current_snapshot() {
        let mut handle = Handle::empty();
        assert!(handle.install(None, || b"Abc".as_slice().into()));
        let old = handle.get().unwrap();
        assert!(!old.may_contain(b'a'));
        assert!(old.may_contain(0));
        assert!(old.may_contain(b'A'));
        assert!(!old.may_contain(b'a'));
        assert_eq!(handle.clear(), Some(3));
        assert!(handle.install(None, || b"abc".as_slice().into()));
        assert!(handle.get().unwrap().may_contain(b'a'));
        assert!(!old.may_contain(b'a'));
        assert_eq!(handle.clear(), Some(3));
    }

    #[cfg(unix)]
    #[test]
    fn racing_readers_only_discard_their_own_snapshot_once() {
        let mut handle = Handle::empty();
        assert!(handle.install(None, || b"old".as_slice().into()));
        let old = handle.get().unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let read = || {
                let pinned = handle.get().unwrap();
                barrier.wait();
                if let Some(len) = handle.discard(&pinned) {
                    assert_eq!(len, 3);
                    assert!(handle.install(None, || b"latest".as_slice().into()));
                    return true;
                }
                false
            };
            let other = scope.spawn(read);
            assert_ne!(read(), other.join().unwrap());
        });
        assert_eq!(handle.discard(&old), None);
        assert_eq!(&old[..], b"old");
        assert_eq!(&handle.get().unwrap()[..], b"latest");
        assert_eq!(handle.clear(), Some(6));
    }
}
