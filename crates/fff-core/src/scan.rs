use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tracing::{error, info};

use crate::FileSync;
use crate::error::Error;
use crate::file_picker::{FFFMode, FilePicker, FilePickerIgnoreOptions, PostScanSnapshot};
use crate::index::snapshot::LayerSnapshot;
use crate::index::{build_bigram_index, sniff_binary_for_non_indexable};
use crate::parallelism::{BACKGROUND_THREAD_POOL, indexing_pool};
use crate::shared::{SharedFilePicker, SharedFrecency};
use crate::types::ContentCacheBudget;
use crate::types::file_io::ScanFile;
use crate::watch::{BackgroundWatcher, WatcherOptions};

#[derive(Clone, Default)]
pub(crate) struct ScanSignals {
    /// Set to `true` while any scan phase is running
    pub(crate) scanning: Arc<AtomicBool>,
    /// Set to `true` once the filesystem watcher has been installed
    pub(crate) watcher_ready: Arc<AtomicBool>,
    /// Indicates that that owning picker was requested to shut down
    pub(crate) cancelled: Arc<AtomicBool>,
    /// Used to resolve conflicts if multiple rescans were triggered in a queue
    pub(crate) rescan_pending: Arc<AtomicBool>,
    /// Set by `post_scan_snapshot`, cleared by `PostScanSnapshot::drop`.
    /// DO NOT set or clear this manually — it is managed exclusively by the
    /// PostScanSnapshot lifecycle.
    pub(crate) post_scan_indexing_active: Arc<AtomicBool>,
}

impl ScanSignals {
    // A replacement picker can use the same root while the former picker is still alive.
    fn owns(&self, picker: &FilePicker) -> bool {
        Arc::ptr_eq(&self.scanning, &picker.signals.scanning)
            && !self.cancelled.load(Ordering::Acquire)
    }
}

/// Which optional phases a scan should run.
#[derive(Clone, Default, Debug)]
pub(crate) struct ScanConfig {
    pub(crate) content_indexing: bool,
    pub(crate) watch: bool,
    pub(crate) auto_cache_budget: bool,
    pub(crate) install_watcher: bool,
    pub(crate) follow_symlinks: bool,
    pub(crate) ignore_options: FilePickerIgnoreOptions,
    pub(crate) enable_fs_root_scanning: bool,
    pub(crate) enable_home_dir_scanning: bool,
}

/// A fully-configured scan job ready to run on a background thread.
///
/// Build with [`ScanJob::from_picker`] (reads all state from the
/// current `FilePicker`) or [`ScanJob::initial`] (for the bootstrap
/// scan, before the picker is published to `SharedPicker`).
pub(crate) struct ScanJob {
    backend: crate::scm::ScmBackend,
    shared_picker: SharedFilePicker,
    shared_frecency: SharedFrecency,
    base_path: PathBuf,
    mode: FFFMode,
    signals: ScanSignals,
    config: ScanConfig,
    /// Walker-maintained counter backing `get_scan_progress` on the UI
    /// side. Reset to 0 at scan start, incremented per-file by the
    /// walker. Shared `Arc` so the UI polls the same atomic.
    scanned_files_counter: Arc<AtomicUsize>,
    trace_span: tracing::Span,
    // A saved base scan replaces the filesystem walk; every later phase
    // (git, post-scan indexing, watcher) runs the same way.
    source: Option<LayerSnapshot>,
}

impl ScanJob {
    pub fn new_rescan(
        shared_picker: &SharedFilePicker,
        shared_frecency: &SharedFrecency,
        snapshot: Option<LayerSnapshot>,
    ) -> Result<Option<Self>, Error> {
        let mut guard = shared_picker.write()?;
        let picker = guard.as_mut().ok_or(Error::FilePickerMissing)?;
        Ok(Self::reserve_rescan(
            picker,
            shared_picker,
            shared_frecency,
            snapshot,
        ))
    }

    fn reserve_rescan(
        picker: &mut FilePicker,
        shared_picker: &SharedFilePicker,
        shared_frecency: &SharedFrecency,
        snapshot: Option<LayerSnapshot>,
    ) -> Option<Self> {
        if picker.is_scan_active()
            || picker
                .signals
                .post_scan_indexing_active
                .load(Ordering::Acquire)
        {
            if snapshot.is_none() {
                picker.signals.rescan_pending.store(true, Ordering::Release);
            }
            return None;
        }

        let backend = picker.scm_backend;
        let mode = picker.mode();
        let signals = picker.scan_signals();
        let scanned_files_counter = picker.scanned_files_counter();
        let base_path = picker.base_path().to_path_buf();
        let trace_span = picker.trace_span();

        let new_scan_config = ScanConfig {
            content_indexing: picker.has_content_indexing(),
            watch: picker.has_watcher(),
            auto_cache_budget: !picker.has_explicit_cache_budget(),
            install_watcher: false, // the watcher is independent of rescan, it is not restarting EVER
            follow_symlinks: picker.follows_symlinks(),
            ignore_options: picker.ignore_options().clone(),
            enable_fs_root_scanning: picker.fs_root_scanning_enabled(),
            enable_home_dir_scanning: picker.home_dir_scanning_enabled(),
        };

        if snapshot.is_some() {
            picker.record_restore_changes();
        }
        signals.scanning.store(true, Ordering::Release);

        Some(Self {
            backend,
            mode,
            signals,
            base_path,
            scanned_files_counter,
            config: new_scan_config,
            shared_picker: shared_picker.clone(),
            shared_frecency: shared_frecency.clone(),
            trace_span,
            source: snapshot,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_initial(
        backend: crate::scm::ScmBackend,
        shared_picker: SharedFilePicker,
        shared_frecency: SharedFrecency,
        base_path: PathBuf,
        mode: FFFMode,
        signals: ScanSignals,
        scanned_files_counter: Arc<AtomicUsize>,
        trace_span: tracing::Span,
        config: ScanConfig,
    ) -> Self {
        Self {
            backend,
            shared_picker,
            shared_frecency,
            base_path,
            mode,
            signals,
            scanned_files_counter,
            config,
            trace_span,
            source: None,
        }
    }

    /// Run the job on `BACKGROUND_THREAD_POOL`. Returns immediately.
    ///
    /// Routed through the pool — and not a fresh `std::thread::spawn` — so the
    /// orchestrator inherits rayon's QoS pin (USER_INITIATED). Without that
    /// pin, an interactive nvim's USER_INTERACTIVE main thread spawns a child
    /// at lower QoS, the walker's Zig worker pool inherits the demotion, and
    /// the kernel drifts those workers onto E-cores. On chromium that turns a
    /// ~800 ms walk into ~3 s.
    pub fn spawn(self) {
        let span = self.trace_span.clone();
        BACKGROUND_THREAD_POOL.spawn(move || {
            let _g = span.enter();
            self.run();
        });
    }

    fn run(self) {
        let Self {
            backend,
            shared_picker,
            shared_frecency,
            base_path,
            mode,
            signals,
            scanned_files_counter,
            config,
            trace_span: _,
            source,
        } = self;

        let scanning = ScanningGuard::new(&signals);
        scanned_files_counter.store(0, Ordering::Relaxed);

        // 1. Walk the file system (or unpack the saved base) into a file list
        let git = FileSync::discover_scm(backend, &base_path, config.ignore_options.disable_git);
        let restored = source.is_some();
        let mut sync = match source {
            Some(snapshot) => {
                let frecency = shared_frecency.read().ok();
                let sync = FileSync::from_snapshot(
                    snapshot,
                    &base_path,
                    git.clone(),
                    frecency.as_deref().and_then(Option::as_ref),
                    mode,
                );
                scanned_files_counter.store(sync.live_count, Ordering::Relaxed);
                sync
            }
            None => match FileSync::walk_filesystem(
                &base_path,
                git.clone(),
                &scanned_files_counter,
                &shared_frecency,
                mode,
                config.follow_symlinks,
                &config.ignore_options,
            ) {
                Ok(sync) => sync,
                Err(e) => {
                    error!(?e, "scan walk failed");
                    return;
                }
            },
        };

        // 2. Populate the file list
        let scm_status_worker;
        let previous;
        if let Ok(mut guard) = shared_picker.write()
            && let Some(picker) = guard.as_mut()
        {
            if !signals.owns(picker) {
                info!("picker replaced between walk and commit, discarding scan");
                return;
            }

            if restored {
                sync.ignore_rules = picker.ignore_rules();
            }
            let live_count = sync.live_count;
            previous = picker.commit_new_sync(sync);
            scm_status_worker = Arc::clone(&picker.scm_status_worker);

            if config.auto_cache_budget && !picker.has_explicit_cache_budget() {
                picker.set_cache_budget(ContentCacheBudget::new_for_repo(live_count));
            }
        } else {
            error!("failed to install scan results into picker");
            return;
        }

        if git.is_some() && !signals.cancelled.load(Ordering::Acquire) {
            Arc::clone(&scm_status_worker)
                .on_workspace_scan(shared_picker.weaken(), shared_frecency.clone());
        }

        // Reserve indexing before marking the walk complete so another scan cannot slip in.
        let snapshot = if !signals.cancelled.load(Ordering::Acquire) {
            shared_picker.read().ok().and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|picker| signals.owns(picker))
                    .and_then(FilePicker::post_scan_snapshot)
            })
        } else {
            None
        };

        drop(scanning);

        // in case we do a rescan, we have to resubscribe a watcher to the new set of directories
        // all the already watched directories are not going to be resubscribed (this is internally deduped)
        if !config.install_watcher && !signals.cancelled.load(Ordering::Acquire) {
            resubscribe_watcher_post_scan(&shared_picker, &signals);
        }

        if let Some(snapshot) = snapshot {
            Self::run_post_scan(&shared_picker, &signals, &config, snapshot, previous);
        }

        // 5. Install filesystem watcher (initial scan only).
        if config.install_watcher && config.watch && !signals.cancelled.load(Ordering::Acquire) {
            let shared_picker: &SharedFilePicker = &shared_picker;
            let shared_frecency: &SharedFrecency = &shared_frecency;
            let base_path: &std::path::Path = &base_path;

            match BackgroundWatcher::new(
                base_path.to_path_buf(),
                git,
                shared_picker.clone(),
                shared_frecency.clone(),
                WatcherOptions {
                    mode,
                    follow_symlinks: config.follow_symlinks,
                    ignore_options: config.ignore_options,
                    enable_fs_root_scanning: config.enable_fs_root_scanning,
                    enable_home_dir_scanning: config.enable_home_dir_scanning,
                },
                scm_status_worker,
                tracing::Span::current(),
            ) {
                Ok(watcher) => {
                    if let Ok(mut guard) = shared_picker.write()
                        && let Some(picker) = guard.as_mut()
                        && picker.base_path() == base_path
                        && signals.owns(picker)
                    {
                        picker.background_watcher = Some(watcher);
                        signals.watcher_ready.store(true, Ordering::Release);
                    }
                }
                Err(e) => error!(?e, "failed to initialize background watcher"),
            };
        }

        // Drain and reserve under the same lock so pending work stays with its picker.
        let follow_up = shared_picker.write().ok().and_then(|mut guard| {
            let picker = guard.as_mut()?;
            if !signals.owns(picker) || !signals.rescan_pending.swap(false, Ordering::AcqRel) {
                return None;
            }
            Self::reserve_rescan(picker, &shared_picker, &shared_frecency, None)
        });
        if let Some(job) = follow_up {
            job.spawn();
        }
    }

    #[tracing::instrument(skip_all, fields(indexing = ?config.content_indexing))]
    fn run_post_scan(
        shared_picker: &SharedFilePicker,
        signals: &ScanSignals,
        config: &ScanConfig,
        mut snapshot: PostScanSnapshot,
        previous: FileSync,
    ) {
        if signals.cancelled.load(Ordering::Acquire) {
            return;
        }
        let arena = snapshot.arena.as_arena_ptr();
        let split = if config.content_indexing {
            snapshot.indexable_count
        } else {
            0
        };
        let (indexable, rest) = snapshot.files.split_at_mut(split);
        previous.skip_unchanged_text(rest, arena);
        drop(previous);
        if config.content_indexing {
            #[cfg(not(windows))]
            snapshot.warmup.select(indexable, rest);
            let pool = indexing_pool();
            let index = build_bigram_index(
                indexable,
                &snapshot.base_path,
                arena,
                pool,
                config.follow_symlinks,
            );
            let updates = pending_updates(indexable);
            if let Ok(mut guard) = shared_picker.write()
                && let Some(picker) = guard.as_mut()
                && signals.owns(picker)
                && picker.base_path() == snapshot.base_path
            {
                install_updates(picker, indexable, 0, updates);
                picker.set_bigram_index(index);
            }
            crate::file_picker::hint_allocator_collect(pool);
        }

        sniff_binary_for_non_indexable(
            rest,
            &snapshot.base_path,
            arena,
            config.follow_symlinks,
            &signals.cancelled,
        );
        let updates = pending_updates(rest);
        if !updates.is_empty()
            && let Ok(guard) = shared_picker.read()
            && let Some(picker) = guard.as_ref().filter(|picker| signals.owns(picker))
        {
            install_updates(picker, rest, split, updates);
        }
    }
}

// Ensures early returns clear the scanning signal.
pub(crate) struct ScanningGuard(Arc<AtomicBool>);

impl ScanningGuard {
    pub(crate) fn new(signals: &ScanSignals) -> Self {
        signals.scanning.store(true, Ordering::Release);
        Self(Arc::clone(&signals.scanning))
    }
}

impl Drop for ScanningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// If the scan encounters new directories created we have to add them to the watch list
/// this is fine because the watcher does deduplicate the entries and doesn't add a lot of
/// garbage notify watchers / fs events streams
#[tracing::instrument(skip_all)]
fn resubscribe_watcher_post_scan(shared_picker: &SharedFilePicker, signals: &ScanSignals) {
    let Ok(guard) = shared_picker.read() else {
        return;
    };
    let Some(picker) = guard.as_ref().filter(|picker| signals.owns(picker)) else {
        return;
    };
    let Some(watcher) = picker.background_watcher.as_ref() else {
        return;
    };

    picker.for_each_dir(|dir: &std::path::Path| {
        watcher.request_watch_dir(dir.to_path_buf());
        std::ops::ControlFlow::Continue(())
    });
}

fn pending_updates(files: &[ScanFile]) -> Vec<usize> {
    files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| f.has_update().then_some(i))
        .collect()
}

fn install_updates(
    picker: &FilePicker,
    files: &mut [ScanFile],
    offset: usize,
    updates: Vec<usize>,
) {
    for i in updates {
        let file = &picker.get_files()[offset + i];
        if files[i].detected_binary {
            file.mark_scanned_binary();
            continue;
        }
        #[cfg(not(windows))]
        files[i].install(file, picker.cache_budget());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_picker::{FilePicker, FilePickerOptions};

    #[test]
    fn guard_marks_only_its_scan_as_active_until_drop() {
        let signals = ScanSignals::default();
        let other = ScanSignals::default();
        let guard = ScanningGuard::new(&signals);
        assert!(signals.scanning.load(Ordering::Acquire));
        assert!(!other.scanning.load(Ordering::Acquire));
        drop(guard);
        assert!(!signals.scanning.load(Ordering::Acquire));
    }

    fn collected(root: &std::path::Path) -> FilePicker {
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.to_string_lossy().into_owned(),
            enable_mmap_cache: false,
            enable_content_indexing: true,
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        picker
    }

    #[test]
    fn only_one_restore_can_reserve_the_picker_and_a_busy_rescan_is_queued() {
        let root = tempfile::tempdir().unwrap();
        let shared = SharedFilePicker::default();
        let picker = collected(root.path());
        let snapshot = picker.export_layer(0).unwrap();
        *shared.write().unwrap() = Some(picker);
        let frecency = SharedFrecency::default();
        let job = ScanJob::new_rescan(&shared, &frecency, Some(snapshot))
            .unwrap()
            .unwrap();

        let snapshot = shared
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .export_layer(0)
            .unwrap();
        assert!(matches!(
            shared.import_base(snapshot, &frecency),
            Err(Error::IndexBusy)
        ));
        shared.trigger_full_rescan_async(&frecency).unwrap();
        assert!(job.signals.rescan_pending.load(Ordering::Acquire));
        job.run();
        assert!(shared.wait_for_indexing_complete(std::time::Duration::from_secs(10)));
    }

    #[cfg(feature = "zlob")]
    #[test]
    fn restoring_a_base_preserves_the_target_ignore_rules() {
        let root = tempfile::tempdir().unwrap();
        git2::Repository::init(root.path()).unwrap();
        std::fs::write(root.path().join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(root.path().join("keep.rs"), "").unwrap();
        let picker = collected(root.path());
        let snapshot = picker.export_layer(0).unwrap();
        let shared = SharedFilePicker::default();
        *shared.write().unwrap() = Some(picker);
        let frecency = SharedFrecency::default();
        ScanJob::new_rescan(&shared, &frecency, Some(snapshot))
            .unwrap()
            .unwrap()
            .run();
        let guard = shared.read().unwrap();
        let rules = guard.as_ref().unwrap().ignore_rules().unwrap();
        assert!(rules.is_ignored(std::path::Path::new("debug.log"), false));
        assert!(!rules.is_ignored(std::path::Path::new("keep.rs"), false));
    }

    #[test]
    fn restoring_a_base_replays_events_received_before_commit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        std::fs::create_dir(path.join("removed")).unwrap();
        for file in ["modified.rs", "deleted.rs", "removed/child.rs"] {
            std::fs::write(path.join(file), "old").unwrap();
        }
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: path.to_string_lossy().into_owned(),
            watch: false,
            enable_content_indexing: true,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let snapshot = picker.export_layer(0).unwrap();
        for i in 0..crate::constants::MAX_OVERFLOW_FILES {
            let file = path.join(format!("session_{i}.rs"));
            std::fs::write(&file, "").unwrap();
            assert!(picker.handle_create_or_modify(&file).is_some());
        }
        let shared = SharedFilePicker::default();
        *shared.write().unwrap() = Some(picker);
        let job = ScanJob::new_rescan(&shared, &SharedFrecency::default(), Some(snapshot))
            .unwrap()
            .unwrap();

        let grown = format!(
            "{}\nunique_restore_suffix\n",
            "z".repeat(crate::constants::MAX_INDEXABLE_FILE_SIZE)
        );
        {
            let mut guard = shared.write().unwrap();
            let picker = guard.as_mut().unwrap();
            for (file, text) in [("added.rs", "updated"), ("modified.rs", grown.as_str())] {
                let file = path.join(file);
                std::fs::write(&file, text).unwrap();
                assert!(picker.handle_create_or_modify(&file).is_some());
            }
            let deleted = path.join("deleted.rs");
            std::fs::remove_file(&deleted).unwrap();
            assert!(picker.remove_file_by_path(&deleted));
            assert_eq!(picker.remove_all_files_in_dir(path.join("removed")), 1);
        }

        job.run();
        let guard = shared.read().unwrap();
        let picker = guard.as_ref().unwrap();
        assert_eq!(picker.live_file_count(), 2);
        assert_eq!(
            picker.get_file_by_path(path.join("added.rs")).unwrap().size,
            7
        );
        assert_eq!(
            picker
                .get_file_by_path(path.join("modified.rs"))
                .unwrap()
                .size,
            grown.len() as u64
        );
        assert!(
            picker
                .get_file_by_path(path.join("deleted.rs"))
                .unwrap()
                .is_deleted()
        );
        assert!(
            picker
                .get_file_by_path(path.join("removed/child.rs"))
                .unwrap()
                .is_deleted()
        );
        let query = crate::grep::parse_grep_query("unique_restore_suffix");
        let options = crate::grep::GrepSearchOptions {
            mode: crate::grep::GrepMode::PlainText,
            time_budget_ms: 0,
            ..Default::default()
        };
        assert_eq!(picker.grep(&query, &options).matches.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn restored_index_checks_target_files_before_indexing() {
        use nix::{sys::stat::Mode, unistd::mkfifo};
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        for name in ["fifo", "link", "grown", "large", "empty"] {
            std::fs::write(
                source.path().join(name),
                if name == "empty" { "" } else { "x" },
            )
            .unwrap();
        }
        let saved = source.path().join("index.fff");
        collected(source.path()).save_layer(0, &saved).unwrap();
        let snapshot = LayerSnapshot::load(saved).unwrap();
        let shared = SharedFilePicker::default();
        *shared.write().unwrap() = Some(collected(target.path()));
        mkfifo(&target.path().join("fifo"), Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        let outside = source.path().join("outside");
        std::fs::write(&outside, "restore_needle").unwrap();
        std::os::unix::fs::symlink(outside, target.path().join("link")).unwrap();
        for name in ["grown", "empty"] {
            std::fs::write(target.path().join(name), "longer restore_needle").unwrap();
        }
        let large = "x".repeat(crate::constants::MAX_INDEXABLE_FILE_SIZE) + "\nrestore_needle";
        std::fs::write(target.path().join("large"), large).unwrap();
        ScanJob::new_rescan(&shared, &SharedFrecency::default(), Some(snapshot))
            .unwrap()
            .unwrap()
            .run();
        let guard = shared.read().unwrap();
        let picker = guard.as_ref().unwrap();
        assert!(picker.bigram_index().is_some());
        let query = crate::grep::parse_grep_query("restore_needle");
        let options = crate::grep::GrepSearchOptions {
            mode: crate::grep::GrepMode::PlainText,
            time_budget_ms: 0,
            ..Default::default()
        };
        assert_eq!(picker.grep(&query, &options).matches.len(), 3);
        drop(guard);
        let mut guard = shared.write().unwrap();
        let picker = guard.as_mut().unwrap();
        picker
            .handle_create_or_modify(target.path().join("link"))
            .unwrap();
        assert_eq!(picker.grep(&query, &options).matches.len(), 3);
    }

    #[test]
    fn post_scan_classifies_the_base_file_that_replaced_an_import() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.png"), "image").unwrap();
        std::fs::write(root.path().join("z.txt"), "text").unwrap();
        for enable_content_indexing in [false, true] {
            let path = root.path().join("payload.unknown");
            let mut picker = FilePicker::new(FilePickerOptions {
                base_path: root.path().to_string_lossy().into_owned(),
                watch: false,
                enable_content_indexing,
                ..Default::default()
            })
            .unwrap();
            picker
                .import_layer(crate::index::snapshot::tests::snapshot(&[
                    "payload.unknown",
                ]))
                .unwrap();
            std::fs::write(&path, b"binary\x00").unwrap();
            let shared = SharedFilePicker::default();
            *shared.write().unwrap() = Some(picker);

            ScanJob::new_rescan(&shared, &SharedFrecency::default(), None)
                .unwrap()
                .unwrap()
                .run();
            let guard = shared.read().unwrap();
            let file = guard.as_ref().unwrap().get_file_by_path(&path).unwrap();
            assert!(!file.is_overflow());
            assert!(file.is_binary());

            let snapshot = guard.as_ref().unwrap().export_layer(0).unwrap();
            assert_eq!(snapshot.indexable_count(), 1);
            assert!(
                snapshot
                    .relative_paths()
                    .eq(["z.txt", "a.png", "payload.unknown"])
            );
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn watcher_edits_win_over_pending_binary_classification() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("data.unknown");
        std::fs::write(&path, b"nul\0").unwrap();
        let mut picker = collected(root.path());
        let mut snapshot = picker.post_scan_snapshot().unwrap();
        sniff_binary_for_non_indexable(
            &mut snapshot.files,
            root.path(),
            snapshot.arena.as_arena_ptr(),
            false,
            &AtomicBool::new(false),
        );
        let binaries = pending_updates(&snapshot.files);
        assert_eq!(binaries, [0]);

        // Same-size writes can also share the same modification timestamp.
        std::fs::write(&path, "text").unwrap();
        picker.handle_create_or_modify(&path).unwrap();
        install_updates(&picker, &mut snapshot.files, 0, binaries);
        assert!(!picker.get_file_by_path(path).unwrap().is_binary());
    }

    #[test]
    fn progress_tracks_post_scan_work_without_a_bigram_index() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("source"), "hello").unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: root.path().to_string_lossy().into_owned(),
            enable_content_indexing: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let snapshot = picker.post_scan_snapshot().unwrap();
        assert!(!picker.get_scan_progress().is_warmup_complete);
        drop(snapshot);
        assert!(picker.get_scan_progress().is_warmup_complete);
    }

    #[test]
    fn a_reserved_restore_cannot_replace_a_new_picker_at_the_same_root() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("old.txt");
        std::fs::write(&path, "old").unwrap();
        let picker = collected(root.path());
        let snapshot = picker.export_layer(0).unwrap();
        let shared = SharedFilePicker::default();
        *shared.write().unwrap() = Some(picker);
        let job = ScanJob::new_rescan(&shared, &SharedFrecency::default(), Some(snapshot))
            .unwrap()
            .unwrap();

        std::fs::rename(path, root.path().join("new.txt")).unwrap();
        let old = shared.write().unwrap().replace(collected(root.path()));
        job.run();
        drop(old);

        let guard = shared.read().unwrap();
        let base = guard.as_ref().unwrap().export_layer(0).unwrap();
        assert_eq!(base.relative_paths().collect::<Vec<_>>(), ["new.txt"]);
    }

    #[test]
    fn replaced_picker_does_not_install_its_bigram_index_into_the_successor() {
        let old_root = tempfile::tempdir().unwrap();
        std::fs::write(old_root.path().join("a.txt"), "unrelated words").unwrap();
        std::fs::write(old_root.path().join("b.txt"), "isolated_marker").unwrap();

        let shared = SharedFilePicker::default();
        let old = collected(old_root.path());
        let signals = old.scan_signals();
        *shared.write().unwrap() = Some(old);
        let snapshot = shared
            .read()
            .unwrap()
            .as_ref()
            .and_then(FilePicker::post_scan_snapshot)
            .unwrap();
        // Keep the old picker alive while replacing it at the same root.
        std::fs::remove_file(old_root.path().join("a.txt")).unwrap();
        std::fs::remove_file(old_root.path().join("b.txt")).unwrap();
        std::fs::write(old_root.path().join("new.txt"), "isolated_marker").unwrap();
        let old = shared.write().unwrap().replace(collected(old_root.path()));
        let config = ScanConfig {
            content_indexing: true,
            watch: false,
            auto_cache_budget: false,
            install_watcher: false,
            follow_symlinks: false,
            ignore_options: Default::default(),
            enable_fs_root_scanning: false,
            enable_home_dir_scanning: false,
        };
        ScanJob::run_post_scan(&shared, &signals, &config, snapshot, FileSync::new());
        drop(old);

        let guard = shared.read().unwrap();
        let picker = guard.as_ref().unwrap();
        assert!(picker.bigram_index().is_none());
        let query = crate::grep::parse_grep_query("isolated_marker");
        let options = crate::grep::GrepSearchOptions {
            time_budget_ms: 0,
            ..Default::default()
        };
        assert_eq!(picker.grep(&query, &options).matches.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn indexed_large_files_recheck_possible_matches_and_same_size_replacements() {
        use crate::grep::{GrepSearchOptions, parse_grep_query};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.txt");
        let mut bytes = b"filler text\n".repeat(crate::constants::MAX_INDEXABLE_FILE_SIZE / 12 + 1);
        let at = crate::types::BINARY_CLASSIFICATION_CHUNK_SIZE - 5;
        bytes[at..at + 10].copy_from_slice(b"MixedToken");
        std::fs::write(&path, &bytes).unwrap();
        std::fs::write(root.path().join("unchanged.txt"), &bytes).unwrap();
        let picker = FilePicker::new(FilePickerOptions {
            base_path: root.path().to_string_lossy().into_owned(),
            enable_mmap_cache: true,
            enable_content_indexing: true,
            watch: false,
            ..Default::default()
        })
        .unwrap();
        let shared = SharedFilePicker::default();
        *shared.write().unwrap() = Some(picker);
        ScanJob::new_rescan(&shared, &SharedFrecency::default(), None)
            .unwrap()
            .unwrap()
            .run();
        let guard = shared.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let opts = GrepSearchOptions {
            time_budget_ms: 0,
            ..Default::default()
        };
        let hits = |term: &str| picker.grep(&parse_grep_query(term), &opts).matches.len();
        let cached = || picker.cache_budget().cached_bytes.load(Ordering::Relaxed);
        let size = cached();
        assert_eq!(size, 2 * 128 * 1024);
        assert_eq!(hits("anotherterm"), 0);
        assert_eq!(cached(), size);
        let new = root.path().join("replacement");
        bytes[at..at + 10].copy_from_slice(b"otherToken");
        std::fs::write(&new, &bytes).unwrap();
        std::fs::rename(new, &path).unwrap();
        assert_eq!(hits("othertoken"), 1);
        assert_eq!(hits("mixedtoken"), 1);
    }
}
