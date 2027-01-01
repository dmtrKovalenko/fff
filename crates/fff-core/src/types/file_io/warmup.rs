use super::ScanFile;
use crate::types::{ContentCacheBudget, FileItem, cache::Stamp};
use std::cmp::Reverse;

pub(super) enum Staged {
    File(Option<(Stamp, Box<[u8]>)>),
    #[cfg(unix)]
    Blocks {
        bits: Box<[u8]>,
        stamp: Option<Stamp>,
    },
}

pub(crate) struct Warmup {
    count: usize,
    bytes: u64,
    max_size: u64,
}

impl Warmup {
    pub(crate) fn new(budget: &ContentCacheBudget, enabled: bool) -> Self {
        Self {
            count: if enabled { budget.max_files } else { 0 },
            bytes: (budget.max_bytes / 16).min(8 * 1024 * 1024),
            max_size: budget.max_file_size,
        }
    }

    pub(crate) fn select(&self, files: &mut [ScanFile], rest: &mut [ScanFile]) {
        let count = self.count.min(1024);
        if count == 0 || self.bytes == 0 {
            return;
        }
        let mut selected: Vec<_> = (0..files.len())
            .filter(|&i| !files[i].needs_stat && (1..=self.max_size).contains(&files[i].size))
            .collect();
        // Take whole files in grep's first-page order, without reopening them.
        let rank = |&i: &usize| (Reverse((files[i].priority, files[i].modified)), i);
        if selected.len() > count {
            selected.select_nth_unstable_by_key(count, rank);
            selected.truncate(count);
        }
        selected.sort_unstable_by_key(rank);
        let mut remaining = self.bytes;
        let mut slots = self.count;
        for i in selected {
            if files[i].size <= remaining {
                remaining -= files[i].size;
                slots -= 1;
                files[i].staged = Some(Box::new(Staged::File(None)));
            }
        }

        #[cfg(unix)]
        {
            // Cover large files outside the bigram index first. Keep the whole files above.
            let slots = slots.min(2048);
            let mut remaining = self.bytes;
            let candidates = rest.iter_mut().chain(files).filter(|file| {
                file.staged.is_none()
                    && file.needs_binary_check()
                    && (32 * 1024..=self.max_size).contains(&file.size)
            });
            for file in candidates.take(slots) {
                let cost = (file.size.next_power_of_two() / 32).min(128 * 1024);
                if cost <= remaining {
                    remaining -= cost;
                    file.staged = Some(Box::new(Staged::Blocks {
                        bits: vec![0; cost as usize].into_boxed_slice(),
                        stamp: None,
                    }));
                }
            }
        }
    }
}

impl ScanFile {
    pub(crate) fn install(&mut self, file: &FileItem, budget: &ContentCacheBudget) {
        let Some(staged) = self.staged.take() else {
            return;
        };
        // An edit or a competing grep may have won while the index was being built.
        if file.state & FileItem::EDITED != 0
            || file.is_deleted()
            || file.is_binary()
            || file.size != self.size
            || file.size > budget.max_file_size
        {
            return;
        }
        match *staged {
            Staged::File(Some((stamp, bytes))) if bytes.len() as u64 == file.size => {
                file.cache_bytes(budget, Some(stamp), || bytes);
            }
            #[cfg(unix)]
            Staged::Blocks {
                bits,
                stamp: Some(stamp),
            } => {
                file.cache_lines(budget, stamp, crate::grep::CachedLines::Blocks(bits));
            }
            _ => {}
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
        let selected = |budget: &ContentCacheBudget, enabled| {
            let mut scan = ScanFile::capture(&files);
            scan[2].priority = 1;
            scan[1].modified = 1;
            Warmup::new(budget, enabled).select(&mut scan, &mut []);
            scan.iter()
                .enumerate()
                .filter_map(|(i, f)| f.has_update().then_some(i))
                .collect::<Vec<_>>()
        };
        assert!(selected(&budget, false).is_empty());
        assert_eq!(selected(&budget, true), [1, 2]);
        let budget = ContentCacheBudget::from_overrides(1, 1024, 0).unwrap();
        assert_eq!(selected(&budget, true), [2]);
        #[cfg(unix)]
        {
            let budget = ContentCacheBudget::from_overrides(2, 128 * 1024, 0).unwrap();
            let mut scan = ScanFile::capture(&files);
            let large = vec![FileItem::new_raw(0, 256 * 1024, 0, None, false); 3];
            let mut rest = ScanFile::capture(&large);
            Warmup::new(&budget, true).select(&mut scan, &mut rest);
            assert_eq!(scan.iter().filter(|f| f.has_update()).count(), 2);
            assert!(!rest.iter().any(ScanFile::has_update));
            Warmup::new(&budget, true).select(&mut [], &mut rest);
            assert_eq!(rest.iter().filter(|f| f.has_update()).count(), 1);
        }
        let warmup = Warmup::new(&ContentCacheBudget::unlimited(), true);
        for (size, count) in [(1, 1024), (16 * 1024, 512)] {
            let files = vec![FileItem::new_raw(0, size, 0, None, false); 1100];
            let mut scan = ScanFile::capture(&files);
            warmup.select(&mut scan, &mut []);
            assert_eq!(scan.iter().filter(|f| f.has_update()).count(), count);
        }
    }

    #[test]
    fn spare_slots_do_not_bypass_the_size_filters() {
        let files = [0, 1, 2, 7, 8].map(|size| FileItem::new_raw(0, size, 0, None, false));
        let mut scan = ScanFile::capture(&files);
        scan[2].needs_stat = true;
        let budget = ContentCacheBudget::from_overrides(5, 512, 7).unwrap();
        Warmup::new(&budget, true).select(&mut scan, &mut []);
        let selected: Vec<_> = scan
            .iter()
            .filter(|f| f.has_update())
            .map(|f| f.size)
            .collect();
        assert_eq!(selected, [1, 7]);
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
        let mut files = vec![item; 6];
        let mut scan = ScanFile::capture(&files);
        Warmup::new(&budget, true).select(&mut scan, &mut []);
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
        files[3].set_deleted(true);
        files[4].set_binary(true);
        let Some(Staged::File(Some((_, bytes)))) = scan[5].staged.as_deref_mut() else {
            panic!("missing staged file");
        };
        *bytes = Box::new(*b"part");
        for (scan, file) in scan.iter_mut().zip(&files) {
            scan.install(file, &budget);
        }
        assert_eq!(&files[0].content.get().unwrap()[..], b"MiXeD");
        assert!(files[1].content.get().is_none());
        assert_eq!(&files[2].content.get().unwrap()[..], b"newer");
        assert!(files[3..].iter().all(|f| f.content.get().is_none()));
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 2);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 10);

        // A watcher started after indexing can miss changes made just before startup.
        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"other").unwrap();
        std::fs::rename(replacement, path).unwrap();
        let reader = SearchFiles::new(root.path(), &budget, 1, 5, false, true);
        assert_eq!(reader.read(&files[0], arena).unwrap(), b"other");
    }

    #[cfg(unix)]
    #[test]
    fn block_summaries_recheck_file_size_and_budget_at_install() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("text");
        let size = 32 * 1024;
        std::fs::write(&path, vec![b'a'; size as usize]).unwrap();
        let mut files = vec![FileItem::new_raw(0, size, 0, None, false); 3];
        let mut scan = ScanFile::capture(&files);
        let budget = ContentCacheBudget::from_overrides(3, 3 * 1024 * 16, size).unwrap();
        Warmup::new(&budget, true).select(&mut [], &mut scan);
        for file in &mut scan {
            assert!(!super::super::is_binary(
                std::fs::File::open(&path).unwrap(),
                &mut [0; 4096],
                Some(file)
            ));
        }

        files[1].size -= 1;
        let smaller = ContentCacheBudget::from_overrides(3, 64 * 1024, size - 1).unwrap();
        scan[0].install(&files[0], &budget);
        scan[1].install(&files[1], &budget);
        scan[2].install(&files[2], &smaller);
        assert!(files[0].content.get().is_some());
        assert!(files[1..].iter().all(|f| f.content.get().is_none()));
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 1024);
        assert_eq!(smaller.cached_bytes.load(Ordering::Relaxed), 0);
    }

    #[cfg(unix)]
    #[test]
    fn summaries_respect_limits_and_discard_incomplete_scans() {
        use super::super::is_binary;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("text");
        let size = crate::constants::MAX_INDEXABLE_FILE_SIZE as u64 + 3;
        let file = FileItem::new_raw(0, size, 0, None, false);
        let mut scan = ScanFile::capture(&[file.clone(), file.clone()]);
        let budget = ContentCacheBudget::from_overrides(1, 2 * 1024 * 1024, size).unwrap();
        Warmup::new(&budget, false).select(&mut [], &mut scan);
        assert!(!scan.iter().any(ScanFile::has_update));
        Warmup::new(&budget, true).select(&mut [], &mut scan);
        assert!(scan[0].has_update() && !scan[1].has_update());

        let mut content = vec![b'a'; size as usize];
        std::fs::write(&path, &content).unwrap();
        let mut chunk = vec![0; 16383];
        assert!(!is_binary(
            std::fs::File::open(&path).unwrap(),
            &mut chunk,
            Some(&mut scan[0])
        ));
        scan[0].install(&file, &budget);
        assert!(file.content.get().is_none());

        Warmup::new(&budget, true).select(&mut [], &mut scan);
        // An odd final byte is fine. A subsequent binary read must clear this stamp.
        assert!(!is_binary(
            std::fs::File::open(&path).unwrap(),
            &mut [0; 8192],
            Some(&mut scan[0])
        ));
        assert!(matches!(
            scan[0].staged.as_deref(),
            Some(Staged::Blocks { stamp: Some(_), .. })
        ));
        content[size as usize - 1] = 0;
        std::fs::write(&path, &content).unwrap();
        chunk.push(0);
        assert!(is_binary(
            std::fs::File::open(&path).unwrap(),
            &mut chunk,
            Some(&mut scan[0])
        ));
        scan[0].install(&file, &budget);
        assert!(file.content.get().is_none());
        assert_eq!(budget.cached_count.load(Ordering::Relaxed), 0);

        // The same budget can cover an indexable file whose full contents would not fit.
        let size = 256 * 1024;
        std::fs::write(&path, &content[..size]).unwrap();
        let mut store = ChunkedPathStoreBuilder::new(1);
        let mut item = FileItem::new_raw(0, size as u64, 0, None, false);
        item.set_path(store.add_file_immediate("text", 0));
        let mut scan = ScanFile::capture(std::slice::from_ref(&item));
        Warmup::new(&budget, true).select(&mut scan, &mut []);
        let mut buf = Vec::new();
        let data = scan[0]
            .read_for_index(root.path(), store.as_arena_ptr(), None, false, &mut buf)
            .unwrap();
        assert_eq!(data, &content[..size]);
        scan[0].install(&item, &budget);
        assert_eq!(budget.cached_bytes.load(Ordering::Relaxed), 8192);
        let reader = SearchFiles::new(root.path(), &budget, 1, size as u64, false, false);
        assert_eq!(
            reader.read(&item, store.as_arena_ptr()).unwrap(),
            &content[..size]
        );
    }
}
