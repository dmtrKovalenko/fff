use crate::constants::MAX_OVERFLOW_FILES;
use crate::error::Error;
use crate::file_picker::{FFFMode, FilePickerIgnoreOptions};
use crate::parallelism::indexing_pool;
use crate::rescan_stats::RescanReason;
use crate::scm::ScmStatusWorker;
use crate::scm::{ScmRepository, ScmWorkspace};
use crate::shared::{SharedFilePicker, SharedFrecency};
use crate::watch::{RawWatchEvent, WatchEventKind};
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
use notify::{Config, EventKind, EventKindMask, PathOp, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, DebouncedEvent, NoCache, new_debouncer_opt};
use parking_lot::Mutex;
use rayon::slice::ParallelSliceMut;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;
use tracing::{Level, debug, error, info, warn};

type Debouncer = notify_debouncer_full::Debouncer<notify::RecommendedWatcher, NoCache>;

/// Owns the file-system watcher and guarantees that all background threads
/// are fully joined before `stop()` / `Drop` returns.
pub struct BackgroundWatcher {
    debouncer: Arc<Mutex<Option<Debouncer>>>,
    watch_tx: Option<mpsc::Sender<WatchTask>>,
    owner_thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Clone, Default)]
pub(crate) struct WatcherOptions {
    pub(crate) mode: FFFMode,
    pub(crate) follow_symlinks: bool,
    pub(crate) ignore_options: FilePickerIgnoreOptions,
    pub(crate) enable_fs_root_scanning: bool,
    pub(crate) enable_home_dir_scanning: bool,
}

struct WatchedRoot {
    base_path: PathBuf,
    git: Option<ScmWorkspace>,
    options: WatcherOptions,
    frecency: SharedFrecency,
    scm_worker: Arc<dyn ScmStatusWorker>,
}

enum WatchTask {
    Subscribe(PathBuf),
    IndexNewDir(PathBuf),
}

const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(50);
/// Minimum seconds between frecency tracks of the same file in AI mode.
/// Prevents score inflation from rapid burst edits by AI agents.
const AI_MODE_COOLDOWN_SECS: u64 = 5 * 60;

impl BackgroundWatcher {
    pub(crate) fn new(
        base_path: PathBuf,
        git: Option<ScmWorkspace>,
        shared_picker: SharedFilePicker,
        shared_frecency: SharedFrecency,
        options: WatcherOptions,
        scm_status_worker: Arc<dyn ScmStatusWorker>,
        trace_span: tracing::Span,
    ) -> Result<Self, Error> {
        info!(
            "Initializing background watcher for path: {}, mode: {:?}",
            base_path.display(),
            options.mode,
        );

        // by default we do not want to allow users to search their FS root, this is very error prone
        // though some consumers would specifically allow that e.g. unikernels, windows disc
        // partition or sub file systems. By default - fail, unless user permits
        let is_fs_root = base_path.parent().is_none();
        // use rust's path api for maximum reliability of the comparison
        let is_home_dir = Some(&base_path) == dirs::home_dir().as_ref();

        if (is_fs_root && !options.enable_fs_root_scanning)
            || (is_home_dir && !options.enable_home_dir_scanning)
        {
            return Err(Error::FilesystemRoot(base_path));
        }

        let (watch_tx, watch_rx) = mpsc::channel::<WatchTask>();
        let owner_weak_picker = shared_picker.weaken();
        let root = Arc::new(WatchedRoot {
            base_path,
            git,
            options,
            frecency: shared_frecency,
            scm_worker: scm_status_worker,
        });
        let debouncer = Self::create_debouncer(&root, &shared_picker, watch_tx.clone())?;

        info!("Background file watcher initialized successfully");

        let debouncer = Arc::new(Mutex::new(Some(debouncer)));
        #[cfg(target_os = "linux")]
        let owner_debouncer = Arc::clone(&debouncer);

        let owner_thread = std::thread::Builder::new()
            .name("fff-watcher-own".into())
            .spawn(move || {
                let _g = trace_span.enter();
                #[cfg(target_os = "linux")]
                let subscribe = |dirs: &[PathBuf]| watch_dirs_nonrecursive(&owner_debouncer, dirs);
                while let Ok(task) = watch_rx.recv() {
                    let Some(strong_picker) = owner_weak_picker.upgrade() else {
                        break;
                    };

                    let (dir, is_new_dir) = match task {
                        WatchTask::Subscribe(dir) => (dir, false),
                        WatchTask::IndexNewDir(dir) => (dir, true),
                    };

                    // Watch the new root before walking it.
                    #[cfg(target_os = "linux")]
                    if !subscribe(std::slice::from_ref(&dir)) {
                        break;
                    }

                    if is_new_dir {
                        index_new_directory(
                            &dir,
                            &root,
                            &strong_picker,
                            #[cfg(target_os = "linux")]
                            subscribe,
                        );
                    }
                }

                tracing::info!("Background watcher is stopped");
            })
            .expect("failed to spawn fff-watcher-owner thread");

        Ok(Self {
            debouncer,
            watch_tx: Some(watch_tx),
            owner_thread: Some(owner_thread),
        })
    }

    fn create_debouncer(
        root: &Arc<WatchedRoot>,
        shared_picker: &SharedFilePicker,
        watch_tx: mpsc::Sender<WatchTask>,
    ) -> Result<Debouncer, Error> {
        let notify_config = Config::default()
            .with_follow_symlinks(false)
            // only the actual modification events, ignore the open syscals that we can generate by
            // our own grep calls and preview window rendering
            .with_event_kinds(EventKindMask::CORE);

        let handler = Arc::clone(root);
        let file_picker = shared_picker.weaken();
        let mut debouncer = new_debouncer_opt(
            notify_debouncer_full::Config::default()
                .with_timeout(DEBOUNCE_TIMEOUT)
                .with_tick_rate(DEBOUNCE_TIMEOUT / 2)
                .with_notify_config(notify_config),
            {
                move |result: DebounceEventResult| match result {
                    Ok(events) => {
                        let Some(file_picker) = file_picker.upgrade() else {
                            return;
                        };

                        let new_dirs = handle_debounced_events(
                            &handler.options,
                            events,
                            &handler.base_path,
                            &handler.git,
                            &file_picker,
                            &handler.frecency,
                            &handler.scm_worker,
                        );

                        for dir in new_dirs {
                            if let Err(e) = watch_tx.send(WatchTask::IndexNewDir(dir)) {
                                error!(?e, "Failed to send directory update error");
                            }
                        }
                    }
                    Err(errors) => {
                        error!("File watcher errors: {:?}", errors);
                    }
                }
            },
            // There is an issue with recommended cache implementation on macos
            // it keeps track of all the files added to the watcher which is not a problem
            // for us because any rename to the file will anyway require the removing from the
            // ordedred index and adding it back with the new name
            NoCache::new(),
        )?;

        let base_path = &root.base_path;
        // FSEvents has a per-process stream cap. Linux inotify needs individual watches.
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            debouncer.watch(base_path.as_path(), RecursiveMode::Recursive)?;
            info!(
                "File watcher initialized with single recursive watch on {}",
                base_path.display(),
            );
        } else {
            debouncer.watch(base_path.as_path(), RecursiveMode::NonRecursive)?;

            const MAX_CONSECUTIVE_WATCH_FAILURES: usize = 16;

            let mut watched = 0usize;
            let mut consecutive_failures = 0usize;

            let mut directories = Vec::new();
            if let Ok(guard) = shared_picker.read()
                && let Some(picker) = guard.as_ref()
            {
                picker.for_each_dir(|dir| {
                    directories.push(PathOp::watch_non_recursive(dir));
                    std::ops::ControlFlow::Continue(())
                });
            }
            // The debouncer keeps sorted roots; append in order and register off-lock.
            indexing_pool().install(|| {
                directories.par_sort_unstable_by(|left, right| left.as_path().cmp(right.as_path()));
            });
            let mut directories = directories.into_iter();
            'register: loop {
                let mut batch = directories.by_ref().take(1024).collect::<Vec<_>>();
                if batch.is_empty() {
                    break;
                }
                loop {
                    let batch_len = batch.len();
                    match debouncer.update_paths(batch) {
                        Ok(()) => {
                            watched += batch_len;
                            consecutive_failures = 0;
                            break;
                        }
                        Err(error) => {
                            let applied = batch_len.saturating_sub(
                                error.remaining.len() + usize::from(error.origin.is_some()),
                            );
                            watched += applied;
                            if applied > 0 {
                                consecutive_failures = 0;
                            }
                            consecutive_failures += 1;
                            if consecutive_failures <= 4 {
                                warn!(
                                    error = %error.source,
                                    path = ?error.origin.as_ref().map(PathOp::as_path),
                                    watched,
                                    "Failed to register directory watch"
                                );
                            }
                            if consecutive_failures >= MAX_CONSECUTIVE_WATCH_FAILURES {
                                warn!(
                                    consecutive_failures,
                                    watched,
                                    "Giving up setting file watcher for all the directories. Check if your system has enough fs watchers limit."
                                );
                                break 'register;
                            }
                            batch = error.remaining;
                            if batch.is_empty() {
                                break;
                            }
                        }
                    }
                }
            }

            tracing::info!(
                ?watched,
                path = ?base_path.display(),
                "File watcher initialized"
            );
        }

        // The .git directory is excluded from the file list but we still need
        // to observe changes that affect git status (staging, unstaging,
        // committing, branch switches, merges, etc)
        if let Some(git) = &root.git {
            for dir in git.backend.watch_dirs(&git.metadata) {
                if dir.is_dir()
                    && let Err(error) = debouncer.watch(&dir, RecursiveMode::NonRecursive)
                {
                    warn!(?dir, %error, "Failed to watch SCM metadata");
                }
            }
        }

        Ok(debouncer)
    }

    /// Signal the watcher to shut down without blocking on its worker
    /// threads. Safe to call from any context, including while holding
    /// the [`SharedFilePicker`] write lock.
    pub fn stop(&mut self) {
        self.watch_tx.take();
        if let Some(debouncer) = self.debouncer.lock().take() {
            debouncer.stop_nonblocking();
        }

        self.owner_thread.take();

        info!("Background file watcher stop signaled");
    }

    pub(crate) fn request_watch_dir(&self, dir: PathBuf) -> bool {
        match self.watch_tx.as_ref() {
            Some(tx) => tx.send(WatchTask::Subscribe(dir)).is_ok(),
            None => false,
        }
    }
}

impl Drop for BackgroundWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[tracing::instrument(name = "fs_events", skip(options, events, shared_picker, shared_frecency, scm_status_worker), fields(mode = ?options.mode), level = Level::DEBUG)]
pub(crate) fn handle_debounced_events(
    options: &WatcherOptions,
    events: Vec<DebouncedEvent>,
    base_path: &Path,
    git_workdir: &Option<ScmWorkspace>,
    shared_picker: &SharedFilePicker,
    shared_frecency: &SharedFrecency,
    scm_status_worker: &Arc<dyn ScmStatusWorker>,
) -> Vec<PathBuf> {
    let repo = git_workdir.as_ref().and_then(|p| p.open().ok());
    let ignore_options = &options.ignore_options;
    // Clone the latest walker's rules once per batch to release the lock before filtering.
    let walker_rules = shared_picker
        .read()
        .ok()
        .and_then(|g| g.as_ref().and_then(|p| p.ignore_rules()));
    let mut filter = IgnoreFilter::new(
        base_path,
        walker_rules,
        repo.as_ref().zip(git_workdir.as_ref()),
        ignore_options.disable_git,
    );
    let mut need_full_git_rescan = false;
    let mut batch_overflow_attempted = false;
    let mut paths_to_remove = Vec::new();
    let mut dirs_to_remove: Vec<&Path> = Vec::new();
    let mut checked_dirs = ahash::AHashSet::new();
    let mut links = ahash::AHashSet::new();
    let mut paths_to_add_or_modify = Vec::new();
    let mut new_dirs_to_watch = Vec::new();
    let mut affected_paths_count = 0usize;
    let mut explicit_renames: Vec<(PathBuf, PathBuf)> = Vec::new();

    let watch_registry = shared_picker.watch_registry();
    let need_events_propagation = watch_registry.is_active();

    let try_trigger_full_rescan = |reason: RescanReason| -> bool {
        match shared_picker.trigger_full_rescan_with_reason(shared_frecency, reason) {
            Ok(true) => {
                warn!(%reason, "Triggering full rescan");
                watch_registry.dispatch_rescan(base_path);
                true
            }
            Ok(false) => false,
            Err(e) => {
                error!(%reason, "Failed to trigger full rescan: {:?}", e);
                false
            }
        }
    };

    for debounced_event in &events {
        // It is very important to not react to the access errors because we inevitably
        // gonna trigger the sync by our own preview or other unnecessary noise
        if matches!(
            debounced_event.event.kind,
            EventKind::Access(
                AccessKind::Read
                    | AccessKind::Open(_)
                    | AccessKind::Close(AccessMode::Read | AccessMode::Execute)
            )
        ) {
            continue;
        }

        // When macOS FSEvents (or other backends) overflow their event buffer, the kernel
        // drops individual events and emits a rescan flag telling us to re-scan the subtree
        if debounced_event.event.need_rescan() {
            let small_and_known = debounced_event.event.paths.len() < 16 // this should be usually one event
                && debounced_event
                    .paths
                    .iter()
                    // but we are smart enough and not falling into the paths
                    .all(|p| !p.is_dir() && !filter.is_ignored(p, false));

            if !small_and_known && try_trigger_full_rescan(RescanReason::KernelEventLoss) {
                return Vec::new();
            }

            // Small batches and throttled rescans fall through: the listed
            // paths are still applied incrementally below.
        }

        tracing::debug!(event = ?debounced_event.event, "Processing FS event");

        // Backends that pair the halves for us hand over [from, to] directly.
        // The per-path pass below still classifies both, we only note the link.
        if let EventKind::Modify(ModifyKind::Name(RenameMode::Both)) = debounced_event.event.kind
            && let [from, to] = debounced_event.event.paths.as_slice()
        {
            explicit_renames.push((from.clone(), to.clone()));
        }

        for path in &debounced_event.event.paths {
            if !options.follow_symlinks
                && !matches!(debounced_event.event.kind, EventKind::Remove(_))
                && let Some(link) = linked_parent(path, base_path, &mut checked_dirs)
            {
                links.insert(link);
                continue;
            }
            let ignore_file_changed = match path.file_name().and_then(|f| f.to_str()) {
                Some(".ignore") => !ignore_options.disable_ignore_files,
                Some(".gitignore") => !ignore_options.disable_git,
                _ => false,
            };
            if ignore_file_changed {
                if path
                    .parent()
                    .is_some_and(|parent| filter.is_ignored(parent, true))
                {
                    continue;
                }

                info!(
                    "Detected change in ignore definition file: {}",
                    path.display()
                );

                if try_trigger_full_rescan(RescanReason::IgnoreFileChanged) {
                    return Vec::new();
                }

                // Throttled: fall through so the ignore file itself stays
                // indexed; the stale rules heal on the next admitted rescan.
            }

            if is_dotgit_change_affecting_status(path, git_workdir) {
                need_full_git_rescan = true;
            }

            // bare repos keep worktree git dirs outside of any `.git` component
            if crate::scm::is_metadata_path(
                path,
                git_workdir.as_ref().map(|workspace| workspace.backend),
            ) || git_workdir
                .as_ref()
                .is_some_and(|workspace| workspace.git_path(path).starts_with(&workspace.metadata))
            {
                continue;
            }

            // Removal events can arrive after a replacement. Rename events can mean either end.
            let kind = match debounced_event.event.kind {
                EventKind::Remove(notify::event::RemoveKind::Folder) => {
                    dirs_to_remove.push(path);
                    continue;
                }
                EventKind::Remove(_) => None,
                _ if options.follow_symlinks => std::fs::metadata(path).ok(),
                _ => std::fs::symlink_metadata(path).ok(),
            };

            match kind {
                Some(meta) if meta.is_symlink() => {
                    links.insert(path.as_path());
                }
                Some(meta) => {
                    if filter.is_ignored(path, meta.is_dir()) {
                        continue;
                    }
                    if !meta.is_dir() {
                        paths_to_add_or_modify.push(path.as_path());
                    } else if !debounced_event.event.need_rescan() {
                        // Walking a throttled rescan marker would bypass the throttle.
                        new_dirs_to_watch.push(path.to_path_buf());
                    }
                }
                None => {
                    let may_be_dir = !matches!(
                        debounced_event.event.kind,
                        EventKind::Remove(notify::event::RemoveKind::File)
                    );
                    paths_to_remove.push((path.as_path(), may_be_dir));
                }
            }
        }

        affected_paths_count += debounced_event.event.paths.len();
        if !batch_overflow_attempted && affected_paths_count > MAX_OVERFLOW_FILES * 4 {
            batch_overflow_attempted = true;
            warn!(
                ?affected_paths_count,
                max = MAX_OVERFLOW_FILES * 4,
                "Too many affected paths in a single batch, triggering full rescan",
            );

            if try_trigger_full_rescan(RescanReason::EventBatchOverflow) {
                return Vec::new();
            }
        }
    }

    // A link can replace a file or a subtree. Several child events may report the same link.
    if !links.is_empty()
        && let Ok(guard) = shared_picker.read()
        && let Some(picker) = guard.as_ref()
    {
        for link in links {
            if picker
                .get_file_by_path(link)
                .is_some_and(|file| !file.is_deleted())
            {
                paths_to_remove.push((link, false));
            } else {
                dirs_to_remove.push(link);
            }
        }
    }

    paths_to_add_or_modify.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    paths_to_add_or_modify.dedup_by(|a, b| a.as_os_str().eq(b.as_os_str()));

    info!(
        "Event processing summary: {} to remove, {} dirs to remove, {} to add/modify, {} new dirs",
        paths_to_remove.len(),
        dirs_to_remove.len(),
        paths_to_add_or_modify.len(),
        new_dirs_to_watch.len()
    );

    if paths_to_remove.is_empty()
        && dirs_to_remove.is_empty()
        && paths_to_add_or_modify.is_empty()
        && !need_full_git_rescan
    {
        debug!("No file index changes to apply");
        return new_dirs_to_watch;
    }

    let mut files_to_update_git_status = Vec::new();
    let mut index_update_rejected = false;
    let mut overflow_count = 0;
    let mut removed_from_dirs = Vec::new();
    // Destination path -> (kind, rename source). One entry per path, so a
    // remove+add pair recognised as a rename collapses into a single event.
    let mut watch_events: ahash::AHashMap<PathBuf, (WatchEventKind, Option<PathBuf>)> =
        ahash::AHashMap::new();
    // Destination -> source for every rename recognised in this batch.
    let mut renames: ahash::AHashMap<PathBuf, PathBuf> = ahash::AHashMap::new();

    if !paths_to_remove.is_empty()
        || !dirs_to_remove.is_empty()
        || !paths_to_add_or_modify.is_empty()
    {
        debug!(
            "Applying file index changes: {} to remove, {} dirs to remove, {} to add/modify",
            paths_to_remove.len(),
            dirs_to_remove.len(),
            paths_to_add_or_modify.len(),
        );

        let Ok(mut guard) = shared_picker.write() else {
            error!("Failed to acquire file picker write lock");
            return new_dirs_to_watch;
        };
        let Some(ref mut picker) = *guard else {
            error!("File picker not initialized");
            return new_dirs_to_watch;
        };

        // Must run before the removals below, while the vanished files still
        // carry their indexed size/mtime.
        renames.extend(detect_renames(
            picker,
            base_path,
            &paths_to_remove,
            &paths_to_add_or_modify,
            &explicit_renames,
        ));

        for (path, may_be_dir) in &paths_to_remove {
            let removed = picker.remove_file_by_path(path);

            if removed {
                if need_events_propagation {
                    watch_events.insert(path.to_path_buf(), (WatchEventKind::Removed, None));
                }
            } else if *may_be_dir {
                // Not an indexed file: likely a dir renamed out of the tree
                // (no Remove(Folder) is emitted), expand it per indexed file.
                dirs_to_remove.push(path);
            }
        }

        // Single index scan for all dirs; misses (never-indexed paths) are free.
        dirs_to_remove.sort_unstable();
        dirs_to_remove.dedup();
        if !dirs_to_remove.is_empty() {
            let dirs = dirs_to_remove.iter().copied();
            if need_events_propagation {
                picker.remove_all_files_in_dirs_with_callback(dirs, |path| {
                    removed_from_dirs.push(path.to_path_buf());
                })
            } else {
                picker.remove_all_files_in_dirs(dirs)
            };
        }

        if need_events_propagation {
            for path in removed_from_dirs.drain(..) {
                watch_events.insert(path, (WatchEventKind::Removed, None));
            }
        }

        files_to_update_git_status.reserve(paths_to_add_or_modify.len());
        let mut landed_renames = ahash::AHashSet::with_capacity(renames.len());
        for path in &paths_to_add_or_modify {
            if !picker.is_restoring_base()
                && picker.watcher_additions() >= MAX_OVERFLOW_FILES
                && picker.get_file_by_path(path).is_none()
            {
                index_update_rejected = true;
                break;
            }

            let existed = need_events_propagation && picker.get_file_by_path(path).is_some();

            if picker.handle_create_or_modify(path).is_some() {
                files_to_update_git_status.push(path.to_path_buf());
                if renames.contains_key(*path) {
                    landed_renames.insert(path.to_path_buf());
                }
                if need_events_propagation {
                    let event = match renames.get(*path) {
                        Some(from) => (WatchEventKind::Renamed, Some(from.clone())),
                        None if existed => (WatchEventKind::Modified, None),
                        None => (WatchEventKind::Created, None),
                    };

                    watch_events.insert(path.to_path_buf(), event);
                }
            } else {
                index_update_rejected = true;
            }
        }

        // A destination the picker rejected is not a rename: its source stays
        // Removed and no history is carried. For the rest, the move is one event.
        renames.retain(|to, _| landed_renames.contains(to));
        if need_events_propagation {
            for from in renames.values() {
                watch_events.remove(from);
            }
        }

        overflow_count = picker.watcher_additions();
    }

    info!(
        files_updated = files_to_update_git_status.len(),
        overflow_count, "File index changes applied",
    );

    let rescan_started = if index_update_rejected || overflow_count > MAX_OVERFLOW_FILES {
        let reason = if index_update_rejected {
            RescanReason::IndexUpdateRejected
        } else {
            RescanReason::OverflowCapacity
        };

        info!(%reason, "Watcher faced limit of index overflow. Triggering rescan");
        try_trigger_full_rescan(reason)
    } else {
        false
    };

    // When the rescan is throttled the incrementally applied changes are
    // still the freshest state we have — propagate them to subscribers.
    if !rescan_started && need_events_propagation {
        watch_registry.dispatch(
            base_path,
            watch_events
                .into_iter()
                .map(|(path, (kind, from))| RawWatchEvent {
                    path,
                    kind,
                    is_ignored: false,
                    from,
                })
                .collect(),
        );
    }

    // Carry the access history onto the new path. Copied, not moved: checking
    // out a revision where the old path exists again must still rank it.
    if !renames.is_empty() {
        let mut carried = Vec::new();
        if let Ok(frecency_guard) = shared_frecency.read()
            && let Some(ref frecency) = *frecency_guard
        {
            for (to, from) in &renames {
                match frecency.copy_history(from, to) {
                    Ok(true) => carried.push(to.clone()),
                    Ok(false) => {}
                    Err(e) => error!(
                        ?from,
                        ?to,
                        "Failed to carry frecency over a rename: {:?}",
                        e
                    ),
                }
            }
        }

        if !carried.is_empty() {
            info!(count = carried.len(), "Carried frecency across renames");
            if let Ok(mut picker_guard) = shared_picker.write()
                && let Some(ref mut picker) = *picker_guard
                && let Ok(frecency_guard) = shared_frecency.read()
                && let Some(ref frecency) = *frecency_guard
            {
                for path in &carried {
                    let _ = picker.update_single_file_frecency(path, frecency);
                }
            }
        }
    }

    // AI mode: auto-track frecency for all modified/created files.
    // Uses a 5-minute cooldown per file to prevent score inflation from rapid
    // burst edits (AI agents often edit the same file many times in minutes).
    // This runs after apply_changes so the picker write lock is released.
    if options.mode.is_ai() && !paths_to_add_or_modify.is_empty() {
        let mut tracked_count = 0usize;
        let shared_base = shared_picker.read().ok().and_then(|guard| {
            guard
                .as_ref()?
                .worktree_shared_base()
                .map(Path::to_path_buf)
        });
        if let Ok(frecency_guard) = shared_frecency.read()
            && let Some(ref frecency) = *frecency_guard
        {
            for path in &paths_to_add_or_modify {
                // Skip if this file was tracked less than 5 minutes ago
                let should_track = match frecency.seconds_since_last_access(path) {
                    Ok(Some(secs)) => secs >= AI_MODE_COOLDOWN_SECS,
                    Ok(None) => true, // Never tracked before
                    Err(_) => true,   // DB error, track anyway
                };
                if !should_track {
                    continue;
                }

                let shared = shared_base
                    .as_deref()
                    .and_then(|shared_base| crate::scm::shared_twin(path, base_path, shared_base));
                if let Err(e) = frecency.track_access_shared(path, shared.as_deref()) {
                    error!("Failed to track frecency for {:?}: {:?}", path, e);
                } else {
                    tracked_count += 1;
                }
            }
            if tracked_count > 0 {
                info!("AI mode: tracked frecency for {} files", tracked_count);
            }
        }

        // Update in-memory frecency scores for tracked files
        if tracked_count > 0
            && let Ok(mut picker_guard) = shared_picker.write()
            && let Some(ref mut picker) = *picker_guard
            && let Ok(frecency_guard) = shared_frecency.read()
            && let Some(ref frecency) = *frecency_guard
        {
            for path in &paths_to_add_or_modify {
                let _ = picker.update_single_file_frecency(path, frecency);
            }
        }
    }

    // do not try to update the paths if we anyway going to rescan everything from scratch
    // no repo => no consumer thread, so don't accumulate paths nobody will drain
    if !index_update_rejected && repo.is_some() {
        if need_full_git_rescan {
            // A full git rescan re-reads every tracked path (including ones that just
            // went clean after a commit), so it already subsumes the per-path update.
            scm_status_worker.request_full_rescan();
        } else if !files_to_update_git_status.is_empty() {
            scm_status_worker.enqueue_paths(files_to_update_git_status);
        }
    }

    new_dirs_to_watch
}

fn index_new_directory(
    dir: &Path,
    root: &WatchedRoot,
    shared_picker: &SharedFilePicker,
    #[cfg(target_os = "linux")] subscribe: impl FnOnce(&[PathBuf]) -> bool,
) {
    let base_path = root.base_path.as_path();
    let git_workdir = &root.git;
    let options = &root.options;
    let repo = git_workdir.as_ref().and_then(|p| p.open().ok());
    let Some(walker_rules) = shared_picker
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|p| p.ignore_rules()))
    else {
        return;
    };
    let ignore_options = &options.ignore_options;

    // Walk from the original root when caller patterns depend on that root.
    let (walk_base, scope) = if ignore_options.extra_ignore.is_empty() {
        (dir, None)
    } else {
        (base_path, Some(dir))
    };

    let walk = match crate::walk::walk_collect_files(
        walk_base,
        git_workdir.as_ref().map(|workspace| workspace.backend),
        options.follow_symlinks,
        1,
        &Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        ignore_options,
        scope,
    ) {
        Ok(walk) => walk,
        Err(e) => {
            warn!(?e, dir = %dir.display(), "Failed to walk new directory");
            return;
        }
    };

    // Subtree-rooted walks still need to check the original root's ignore rules.
    let mut filter = IgnoreFilter::new(
        base_path,
        walker_rules,
        repo.as_ref().zip(git_workdir.as_ref()),
        ignore_options.disable_git,
    );
    let mut join_unless_ignored = |relative_path: &str, is_dir: bool| -> Option<PathBuf> {
        let path = walk_base.join(relative_path);
        (scope.is_some() || !filter.is_ignored(&path, is_dir)).then_some(path)
    };

    let files_to_add: Vec<PathBuf> = walk
        .pairs
        .iter()
        .filter_map(|(_, path)| join_unless_ignored(path, false))
        .collect();

    // Subscribe before the index exposes these paths. Callers can create more files immediately.
    #[cfg(target_os = "linux")]
    {
        let subdirs: Vec<PathBuf> = walk
            .dirs
            .iter()
            .filter_map(|path| join_unless_ignored(path.trim_end_matches('/'), true))
            .collect();

        if !subscribe(&subdirs) {
            return;
        }
    }

    if files_to_add.is_empty() {
        return;
    }

    let mut indexed_files = Vec::with_capacity(files_to_add.len().min(MAX_OVERFLOW_FILES));
    let mut index_update_rejected = false;
    {
        let Ok(mut guard) = shared_picker.write() else {
            return;
        };

        let Some(ref mut picker) = *guard else {
            return;
        };

        for path in files_to_add {
            if picker.handle_create_or_modify(&path).is_some() {
                indexed_files.push(path);
            } else {
                index_update_rejected = true;
                break;
            }
        }
    }
    let added = indexed_files.len();

    let watch_registry = shared_picker.watch_registry();
    // Capacity rejection cannot fall back to incremental processing if a rescan is throttled.
    let rescan_started = if index_update_rejected {
        match shared_picker.trigger_full_rescan_async(&root.frecency) {
            Ok(()) => {
                watch_registry.dispatch_rescan(base_path);
                true
            }
            Err(e) => {
                error!(?e, dir = %dir.display(), "Failed to rescan after new-directory overflow");
                false
            }
        }
    } else {
        false
    };

    if !rescan_started && watch_registry.is_active() {
        let events = indexed_files
            .iter()
            .map(|path| RawWatchEvent {
                path: path.clone(),
                kind: WatchEventKind::Created,
                is_ignored: false,
                from: None,
            })
            .collect();

        watch_registry.dispatch(base_path, events);
    }

    if !rescan_started && repo.is_some() {
        root.scm_worker.enqueue_paths(indexed_files);
    }

    debug!(
        "Indexed new {} files from new directory {}",
        added,
        dir.display(),
    );
}

#[cfg(target_os = "linux")]
fn watch_dirs_nonrecursive(debouncer: &Mutex<Option<Debouncer>>, dirs: &[PathBuf]) -> bool {
    let mut guard = debouncer.lock();
    let Some(debouncer) = guard.as_mut() else {
        return false;
    };

    for dir in dirs {
        if let Err(e) = debouncer.watch(dir, RecursiveMode::NonRecursive) {
            warn!(
                ?e,
                dir = %dir.display(),
                "Failed to init watcher for new directory"
            );
        }
    }

    true
}

struct IgnoreFilter<'a> {
    base_path: &'a Path,
    // Ignore rules from the last walk.
    rules: Option<Arc<crate::walk::WalkIgnoreRules>>,
    // Consult the active repository when the walker has no cached rules.
    repo: Option<(&'a ScmRepository, &'a ScmWorkspace)>,
    disable_git: bool,
}

impl<'a> IgnoreFilter<'a> {
    fn new(
        base_path: &'a Path,
        rules: Option<Arc<crate::walk::WalkIgnoreRules>>,
        repo: Option<(&'a ScmRepository, &'a ScmWorkspace)>,
        disable_git: bool,
    ) -> Self {
        Self {
            base_path,
            rules,
            repo,
            disable_git,
        }
    }

    fn is_ignored(&mut self, path: &Path, is_dir: bool) -> bool {
        if let Some(rules) = self.rules.as_mut() {
            let Ok(relative) = path.strip_prefix(self.base_path) else {
                return false;
            };
            // Ripgrep caches directory rules. Start each batch with the unloaded matcher.
            #[cfg(not(feature = "zlob"))]
            let rules = Arc::make_mut(rules);
            return rules.is_ignored(relative, is_dir);
        }
        match self.repo {
            Some((repo, workspace)) => repo.is_ignored(&workspace.git_path(path)),
            None if self.disable_git => false,
            // No repo and no rules: the non-code-dir heuristic, applied to the
            // base-relative path so ancestors of the base (e.g. a temp dir
            // under AppData/Local on Windows) never match.
            None => crate::ignore::is_non_code_directory(
                path.strip_prefix(self.base_path).unwrap_or(path),
            ),
        }
    }
}

fn linked_parent<'a>(
    path: &'a Path,
    base: &Path,
    checked: &mut ahash::AHashSet<&'a Path>,
) -> Option<&'a Path> {
    let parent = path.parent()?;
    if parent == base || checked.contains(parent) || !parent.starts_with(base) {
        return None;
    }
    // Check from the root down. A delayed child event can outlive a directory replacement.
    let pending: smallvec::SmallVec<[_; 8]> = parent
        .ancestors()
        .take_while(|&dir| dir != base && !checked.contains(dir))
        .collect();
    for dir in pending.into_iter().rev() {
        if dir.is_symlink() {
            return Some(dir);
        }
        checked.insert(dir);
    }
    None
}

fn is_dotgit_change_affecting_status(changed: &Path, workspace: &Option<ScmWorkspace>) -> bool {
    workspace.as_ref().is_some_and(|workspace| {
        workspace
            .git_path(changed)
            .strip_prefix(&workspace.metadata)
            .is_ok_and(|relative| workspace.backend.status_metadata_changed(relative))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileIdentity {
    size: u64,
    mtime: u64,
}

// Returns destination -> source. Explicit pairs from the OS win outright; the
// rest is inferred from files that kept their exact size and mtime. Call while
// the removed paths are still indexed — that is the only source of their
// metadata once they are gone from disk.
fn detect_renames(
    picker: &crate::file_picker::FilePicker,
    base_path: &Path,
    paths_to_remove: &[(&Path, bool)],
    paths_to_add_or_modify: &[&Path],
    explicit: &[(PathBuf, PathBuf)],
) -> ahash::AHashMap<PathBuf, PathBuf> {
    // Subscribers only ever see paths relative to the base, so a move that
    // crosses the boundary stays a plain removal or creation.
    let mut renames: ahash::AHashMap<PathBuf, PathBuf> = explicit
        .iter()
        .filter(|(from, to)| from != to && from.starts_with(base_path) && to.starts_with(base_path))
        .map(|(from, to)| (to.clone(), from.clone()))
        .collect();

    if paths_to_remove.is_empty() || paths_to_add_or_modify.is_empty() {
        return renames;
    }

    let explicit_sources: ahash::AHashSet<&Path> = renames.values().map(PathBuf::as_path).collect();
    let removed: Vec<(PathBuf, FileIdentity)> = paths_to_remove
        .iter()
        .filter(|(path, _)| !explicit_sources.contains(path))
        .filter_map(|(path, _)| {
            let file = picker.get_file_by_path(path)?;
            Some((
                path.to_path_buf(),
                FileIdentity {
                    size: file.size,
                    mtime: file.modified,
                },
            ))
        })
        .collect();

    let added: Vec<(PathBuf, FileIdentity)> = paths_to_add_or_modify
        .iter()
        .filter(|path| !renames.contains_key(**path))
        // A path already live in the index was edited, not moved into place.
        .filter(|path| {
            picker
                .get_file_by_path(path)
                .is_none_or(|file| file.is_deleted())
        })
        .filter_map(|path| {
            let meta = std::fs::metadata(path).ok()?;
            let mtime = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            Some((
                path.to_path_buf(),
                FileIdentity {
                    size: meta.len(),
                    mtime,
                },
            ))
        })
        .collect();

    for (from, to) in pair_renames_by_identity(&removed, &added) {
        renames.insert(to, from);
    }

    renames
}

// Pair a removed with an added path when they are the only two files in the
// batch sharing a (size, mtime) — a rename preserves both exactly. Uniqueness
// on both sides is what stops bulk operations from cross-wiring histories.
fn pair_renames_by_identity(
    removed: &[(PathBuf, FileIdentity)],
    added: &[(PathBuf, FileIdentity)],
) -> Vec<(PathBuf, PathBuf)> {
    if removed.is_empty() || added.is_empty() {
        return Vec::new();
    }

    // `None` marks an identity claimed by more than one distinct path. The OS
    // repeats a path within a batch (FSEvents does routinely), and a repeat is
    // still one candidate, not a collision.
    fn index_by_identity(
        entries: &[(PathBuf, FileIdentity)],
    ) -> ahash::AHashMap<FileIdentity, Option<&Path>> {
        let mut by_identity: ahash::AHashMap<FileIdentity, Option<&Path>> =
            ahash::AHashMap::default();
        for (path, identity) in entries {
            by_identity
                .entry(*identity)
                .and_modify(|slot| {
                    if *slot != Some(path.as_path()) {
                        *slot = None;
                    }
                })
                .or_insert(Some(path.as_path()));
        }
        by_identity
    }

    let sources = index_by_identity(removed);
    let targets = index_by_identity(added);

    targets
        .into_iter()
        .filter_map(|(identity, target)| {
            let target = target?;
            let source = (*sources.get(&identity)?)?;
            Some((source.to_path_buf(), target.to_path_buf()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_picker::{FilePicker, FilePickerOptions};
    use crate::watch::{WatchEvent, WatchOptions};
    use notify::Event;
    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[cfg(unix)]
    #[test]
    fn link_checks_stop_at_the_root_and_ignore_events_outside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let alias = tmp.path().join("alias");
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("root/src")).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let base = alias.join("root");
        let mut checked = ahash::AHashSet::new();
        let inside = base.join("src/lib.rs");
        let outside = alias.join("other.rs");
        assert_eq!(linked_parent(&inside, &base, &mut checked), None);
        assert_eq!(linked_parent(&outside, &base, &mut checked), None);
        assert_eq!(checked.len(), 1);
        assert!(checked.contains(base.join("src").as_path()));
    }

    #[test]
    fn fallback_ignore_checks_only_the_relative_path_when_git_is_enabled() {
        let base = Path::new("node_modules/project");
        let mut filter = IgnoreFilter::new(base, None, None, false);
        let dependency = base.join("node_modules/lib");
        assert!(filter.is_ignored(&dependency, true));
        assert!(!filter.is_ignored(&base.join("src"), true));
        let mut disabled = IgnoreFilter::new(base, None, None, true);
        assert!(!disabled.is_ignored(&dependency, true));
    }

    #[test]
    fn explicit_moves_need_distinct_endpoints_inside_the_watched_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        let outside = base.parent().unwrap().join("outside");
        let moves = [
            (base.join("a"), base.join("b")),
            (base.join("same"), base.join("same")),
            (outside.clone(), base.join("in")),
            (base.join("out"), outside),
        ];
        let result = detect_renames(&picker, base, &[], &[], &moves);
        assert_eq!(result.len(), 1);
        assert_eq!(result[&base.join("b")], base.join("a"));
    }

    #[test]
    fn overflow_admission_is_bounded_without_rejecting_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        for i in 0..MAX_OVERFLOW_FILES {
            let path = base.join(format!("file-{i}.txt"));
            std::fs::write(&path, "initial").unwrap();
            assert!(picker.handle_create_or_modify(&path).is_some());
        }
        let extra = base.join("extra.txt");
        std::fs::write(&extra, "extra").unwrap();
        assert!(picker.add_new_file(&extra).is_none());
        assert_eq!(picker.get_overflow_files().len(), MAX_OVERFLOW_FILES);

        let existing = base.join("file-0.txt");
        std::fs::write(&existing, "modified content").unwrap();
        assert!(picker.handle_create_or_modify(&existing).is_some());
        assert_eq!(picker.get_overflow_files().len(), MAX_OVERFLOW_FILES);
    }

    #[test]
    fn new_directory_overflow_rescans_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let git =
            cfg!(any(feature = "libgit2", feature = "gitoxide")).then(|| git_workspace(&base));
        let shared_picker = SharedFilePicker::default();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        *shared_picker.write().unwrap() = Some(picker);
        shared_picker.rebase_watches(&base);
        let (sender, receiver) = mpsc::channel::<Vec<WatchEvent>>();
        shared_picker
            .watch_registry()
            .subscribe(
                &base,
                "**",
                WatchOptions::default(),
                Box::new(move |_, events| {
                    let _ = sender.send(events.to_vec());
                }),
            )
            .unwrap();

        let dir = base.join("new-directory");
        std::fs::create_dir(&dir).unwrap();
        for i in 0..MAX_OVERFLOW_FILES * 2 {
            std::fs::write(dir.join(format!("file-{i}.txt")), "content").unwrap();
        }
        let nested = dir.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("child.txt"), "text").unwrap();
        let root = WatchedRoot {
            base_path: base.clone(),
            git,
            options: WatcherOptions::default(),
            frecency: SharedFrecency::noop(),
            scm_worker: crate::scm::ScmBackend::configured().create_worker(Arc::default()),
        };
        index_new_directory(
            &dir,
            &root,
            &shared_picker,
            #[cfg(target_os = "linux")]
            |dirs| {
                assert!(dirs.contains(&nested));
                let guard = shared_picker.read().unwrap();
                assert!(guard.as_ref().unwrap().get_files().is_empty());
                true
            },
        );
        assert_eq!(root.scm_worker.pending_paths(), 0);
        {
            let guard = shared_picker.read().unwrap();
            assert!(guard.as_ref().unwrap().get_overflow_files().len() <= MAX_OVERFLOW_FILES);
        }
        let marker = base.join("after-overflow.txt");
        shared_picker.watch_registry().dispatch(
            &base,
            vec![RawWatchEvent {
                path: marker.clone(),
                kind: WatchEventKind::Removed,
                is_ignored: false,
                from: None,
            }],
        );
        let events = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, WatchEventKind::Rescan);
        assert_eq!(events[0].path, base);
        let next = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].kind, WatchEventKind::Removed);
        assert_eq!(next[0].path, marker);
        assert!(shared_picker.wait_for_indexing_complete(Duration::from_secs(10)));
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        for i in 0..MAX_OVERFLOW_FILES * 2 {
            assert!(
                picker
                    .get_file_by_path(dir.join(format!("file-{i}.txt")))
                    .is_some()
            );
        }
        assert_eq!(picker.get_overflow_files().len(), 0);
    }

    #[test]
    fn replacement_batch_emits_one_modified_event() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let path = base.join("file.txt");
        std::fs::write(&path, "before").unwrap();

        let shared_picker = SharedFilePicker::default();
        let shared_frecency = SharedFrecency::noop();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        shared_picker.rebase_watches(&base);
        *shared_picker.write().unwrap() = Some(picker);

        let (sender, receiver) = mpsc::channel::<Vec<WatchEvent>>();
        shared_picker
            .watch_registry()
            .subscribe(
                &base,
                "**",
                WatchOptions::default(),
                Box::new(move |_, events| sender.send(events.to_vec()).unwrap()),
            )
            .unwrap();

        std::fs::write(&path, "after").unwrap();
        let now = Instant::now();
        let events = vec![
            DebouncedEvent::new(
                Event::new(EventKind::Remove(RemoveKind::File)).add_path(path.clone()),
                now,
            ),
            DebouncedEvent::new(
                Event::new(EventKind::Create(CreateKind::File)).add_path(path.clone()),
                now,
            ),
            DebouncedEvent::new(
                Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                    .add_path(path.clone()),
                now,
            ),
        ];

        let worker = crate::scm::ScmBackend::configured().create_worker(Arc::default());
        handle_debounced_events(
            &WatcherOptions::default(),
            events,
            &base,
            &None,
            &shared_picker,
            &shared_frecency,
            &worker,
        );
        assert_eq!(worker.pending_paths(), 0);

        let received = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].path, path);
        assert_eq!(received[0].kind, WatchEventKind::Modified);
    }

    fn identity(size: u64, mtime: u64) -> FileIdentity {
        FileIdentity { size, mtime }
    }

    fn entry(path: &str, size: u64, mtime: u64) -> (PathBuf, FileIdentity) {
        (PathBuf::from(path), identity(size, mtime))
    }

    #[test]
    fn unique_size_and_mtime_pairs_as_a_rename() {
        let pairs = pair_renames_by_identity(
            &[entry("/w/old.rs", 120, 1_700_000_000)],
            &[entry("/w/new.rs", 120, 1_700_000_000)],
        );

        assert_eq!(
            pairs,
            vec![(PathBuf::from("/w/old.rs"), PathBuf::from("/w/new.rs"))]
        );
    }

    #[test]
    fn ambiguous_identities_are_never_paired() {
        let two_removed = pair_renames_by_identity(
            &[entry("/w/a.rs", 10, 5), entry("/w/b.rs", 10, 5)],
            &[entry("/w/c.rs", 10, 5)],
        );
        assert!(
            two_removed.is_empty(),
            "two removed files sharing an identity are ambiguous: {two_removed:?}"
        );

        let two_added = pair_renames_by_identity(
            &[entry("/w/a.rs", 10, 5)],
            &[entry("/w/b.rs", 10, 5), entry("/w/c.rs", 10, 5)],
        );
        assert!(
            two_added.is_empty(),
            "two added files sharing an identity are ambiguous: {two_added:?}"
        );
    }

    #[test]
    fn a_repeated_path_is_one_candidate_not_a_collision() {
        // FSEvents routinely reports the same path several times per batch.
        let pairs = pair_renames_by_identity(
            &[entry("/w/old.rs", 15, 99), entry("/w/old.rs", 15, 99)],
            &[entry("/w/new.rs", 15, 99), entry("/w/new.rs", 15, 99)],
        );

        assert_eq!(
            pairs,
            vec![(PathBuf::from("/w/old.rs"), PathBuf::from("/w/new.rs"))]
        );
    }

    #[test]
    fn empty_files_are_paired_only_when_unambiguous() {
        let unique = pair_renames_by_identity(&[entry("/w/a", 0, 7)], &[entry("/w/b", 0, 7)]);
        assert_eq!(
            unique,
            vec![(PathBuf::from("/w/a"), PathBuf::from("/w/b"))],
            "a lone empty file still has a usable identity"
        );

        let colliding = pair_renames_by_identity(
            &[entry("/w/a", 0, 7), entry("/w/b", 0, 7)],
            &[entry("/w/c", 0, 7), entry("/w/d", 0, 7)],
        );
        assert!(colliding.is_empty(), "{colliding:?}");
    }

    #[test]
    fn differing_metadata_is_not_a_rename() {
        // git checkout rewrites mtime, so branch switches must never pair.
        let fresh_mtime = pair_renames_by_identity(
            &[entry("/w/old.rs", 120, 1_700_000_000)],
            &[entry("/w/new.rs", 120, 1_700_000_900)],
        );
        assert!(fresh_mtime.is_empty(), "{fresh_mtime:?}");

        let other_size = pair_renames_by_identity(
            &[entry("/w/old.rs", 120, 1_700_000_000)],
            &[entry("/w/new.rs", 121, 1_700_000_000)],
        );
        assert!(other_size.is_empty(), "{other_size:?}");
    }

    #[test]
    fn independent_identities_pair_side_by_side() {
        let pairs = pair_renames_by_identity(
            &[entry("/w/a.rs", 10, 1), entry("/w/b.rs", 20, 2)],
            &[entry("/w/y.rs", 20, 2), entry("/w/x.rs", 10, 1)],
        );

        let mut pairs = pairs;
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                (PathBuf::from("/w/a.rs"), PathBuf::from("/w/x.rs")),
                (PathBuf::from("/w/b.rs"), PathBuf::from("/w/y.rs")),
            ]
        );
    }

    fn git_workspace(base: &Path) -> ScmWorkspace {
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(base)
            .status()
            .unwrap();
        assert!(status.success());
        crate::scm::ScmBackend::configured().discover(base).unwrap()
    }

    #[cfg(any(feature = "libgit2", feature = "gitoxide"))]
    #[test]
    fn dotgit_status_filter_matches_worktree_state_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = git_workspace(tmp.path());
        let git_dir = workspace.metadata.clone();
        let repo = Some(workspace);

        let affecting = ["index", "HEAD", "logs/HEAD", "MERGE_HEAD"];
        for p in affecting {
            assert!(
                is_dotgit_change_affecting_status(&git_dir.join(p), &repo),
                "{p} must trigger a git status rescan"
            );
        }

        // Ref-only updates (fetch/push/tags) and commit scratch files must not.
        let non_affecting = [
            "index.lock",
            "refs/heads/main",
            "refs/heads/main.lock",
            "logs/refs/remotes/origin/main",
            "COMMIT_EDITMSG",
            "packed-refs",
        ];
        for p in non_affecting {
            assert!(
                !is_dotgit_change_affecting_status(&git_dir.join(p), &repo),
                "{p} must NOT trigger a git status rescan"
            );
        }

        // Worktree paths outside .git never match.
        assert!(!is_dotgit_change_affecting_status(
            &tmp.path().join("src/main.rs"),
            &repo
        ));
        assert!(!is_dotgit_change_affecting_status(
            &git_dir.join("index"),
            &None
        ));
    }
}
