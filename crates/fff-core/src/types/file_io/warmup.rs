use super::ScanFile;
use crate::types::{ContentCacheBudget, FileItem, cache::Stamp};
use std::cmp::Reverse;

#[derive(Default)]
pub(super) struct Staged {
    pub(super) bytes: Box<[u8]>,
    pub(super) stamp: Option<Stamp>,
}

pub(crate) struct Warmup {
    count: usize,
    bytes: u64,
    max_size: u64,
}

impl Warmup {
    pub(crate) fn new(budget: &ContentCacheBudget, enabled: bool) -> Self {
        Self {
            count: if enabled {
                budget.max_files.min(1024)
            } else {
                0
            },
            bytes: (budget.max_bytes / 16).min(8 * 1024 * 1024),
            max_size: budget.max_file_size,
        }
    }

    pub(crate) fn select(&self, files: &mut [ScanFile]) -> Vec<usize> {
        if self.count == 0 || self.bytes == 0 {
            return Vec::new();
        }
        let mut selected: Vec<_> = (0..files.len())
            .filter(|&i| !files[i].needs_stat && (1..=self.max_size).contains(&files[i].size))
            .collect();
        // Use grep's first-page order, off the picker lock and without opening files again.
        let rank = |&i: &usize| (Reverse((files[i].priority, files[i].modified)), i);
        if selected.len() > self.count {
            selected.select_nth_unstable_by_key(self.count, rank);
            selected.truncate(self.count);
        }
        selected.sort_unstable_by_key(rank);
        let mut remaining = self.bytes;
        selected.retain(|&i| {
            if files[i].size > remaining {
                return false;
            }
            remaining -= files[i].size;
            files[i].staged = Some(Box::default());
            true
        });
        selected
    }
}

impl ScanFile {
    pub(crate) fn install(&mut self, file: &FileItem, budget: &ContentCacheBudget) {
        let Some(staged) = self.staged.take() else {
            return;
        };
        // An edit or a competing grep may have won while the index was being built.
        if file.state & FileItem::EDITED == 0
            && !file.is_deleted()
            && !file.is_binary()
            && file.size == self.size
            && file.size <= budget.max_file_size
            && staged.bytes.len() as u64 == file.size
            && staged.stamp.is_some()
        {
            file.cache_bytes(budget, staged.stamp, || staged.bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simd_path::ChunkedPathStoreBuilder;
    use crate::types::SearchFiles;
    use std::sync::atomic::Ordering;

    #[test]
    fn selection_honors_priority_and_all_limits() {
        let budget = ContentCacheBudget::from_overrides(3, 160, 7).unwrap();
        let files = [4, 4, 6, 3, 8].map(|size| FileItem::new_raw(0, size, 0, None, false));
        let mut scan = ScanFile::capture(&files);
        scan[2].priority = 1;
        scan[1].modified = 1;
        assert!(Warmup::new(&budget, false).select(&mut scan).is_empty());
        assert_eq!(Warmup::new(&budget, true).select(&mut scan), [2, 1]);
        let budget = ContentCacheBudget::from_overrides(1, 1024, 0).unwrap();
        assert_eq!(Warmup::new(&budget, true).select(&mut scan), [2]);

        let warmup = Warmup::new(&ContentCacheBudget::unlimited(), true);
        for (size, count) in [(1, 1024), (16 * 1024, 512)] {
            let files = vec![FileItem::new_raw(0, size, 0, None, false); 1100];
            let mut scan = ScanFile::capture(&files);
            assert_eq!(warmup.select(&mut scan).len(), count);
        }
    }

    #[test]
    fn indexing_keeps_original_bytes_and_defers_to_concurrent_edits_and_reads() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("code");
        std::fs::write(&path, b"MiXeD").unwrap();
        let budget = ContentCacheBudget::default();
        let mut store = ChunkedPathStoreBuilder::new(1);
        let mut item = FileItem::new_raw(0, 5, 0, None, false);
        item.set_path(store.add_file_immediate("code", 0));
        let mut files = [item.clone(), item.clone(), item];
        let mut scan = ScanFile::capture(&files);
        let selected = Warmup::new(&budget, true).select(&mut scan);
        let arena = store.as_arena_ptr();
        let mut scratch = Vec::new();
        for file in &mut scan {
            let bytes = file
                .read_for_index(root.path(), arena, None, false, &mut scratch)
                .unwrap();
            assert_eq!(bytes, b"MiXeD");
            scratch.fill(0);
        }
        files[1].mark_edited();
        files[2].cache_bytes(&budget, None, || Box::new(*b"newer"));
        for i in selected {
            scan[i].install(&files[i], &budget);
        }
        assert_eq!(&files[0].content.get().unwrap()[..], b"MiXeD");
        assert!(files[1].content.get().is_none());
        assert_eq!(&files[2].content.get().unwrap()[..], b"newer");
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 2);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 10);

        // A watcher started after indexing can miss changes made just before startup.
        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"other").unwrap();
        std::fs::rename(replacement, path).unwrap();
        let reader = SearchFiles::new(root.path(), &budget, 1, 5, false, true);
        let mut scratch = crate::types::SearchBuffer::default();
        assert_eq!(
            reader.read(&files[0], arena, &mut scratch).unwrap(),
            b"other"
        );
    }
}
