use crate::file_picker::{
    FilePickerIgnoreOptions, is_ambiguous_binary_name, is_known_binary_extension_basename,
    starts_with_binary_content,
};
use crate::ignore::IGNORED_DIRS;
use crate::path_utils::fits_path_buffer;
use crate::types::FileItem;
use crate::walk::{WalkIgnoreRules, WalkOutput};
use parking_lot::Mutex;
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;
use zlob::walk::{WalkBuilder, WalkFlags, WalkMetadata, WalkState};

const PROGRESS_STEP: usize = 13;

// Keep adjacent workers' locks and vector headers on separate cache lines.
#[repr(align(128))]
#[derive(Default)]
struct WorkerFiles {
    pairs: Vec<(FileItem, String)>,
    dirs: Vec<String>,
}

#[tracing::instrument(skip_all, name = "zlob walker", level = "info")]
pub(crate) fn walk_collect_files(
    base_path: &Path,
    backend: Option<crate::scm::ScmBackend>,
    follow_symlinks: bool,
    threads: usize,
    synced_files_count: &Arc<AtomicUsize>,
    ignore_options: &FilePickerIgnoreOptions,
    scope: Option<&Path>,
) -> crate::Result<WalkOutput> {
    let use_non_git_defaults = backend.is_none() && !ignore_options.disable_git;
    let mut flags = WalkFlags::GITIGNORE;
    if ignore_options.disable_git {
        flags |= WalkFlags::SKIP_GITIGNORE | WalkFlags::NO_GIT_EXCLUDE | WalkFlags::NO_GIT_GLOBAL;
    }
    if ignore_options.disable_ignore_files {
        flags |= WalkFlags::SKIP_DOT_IGNORE;
    }
    if use_non_git_defaults {
        flags |= WalkFlags::SKIP_HIDDEN;
    }
    if follow_symlinks {
        flags |= WalkFlags::FOLLOW_SYMLINKS;
    }

    let mut builder = WalkBuilder::new(base_path)
        .map_err(|e| crate::Error::WalkFailed(format!("WalkBuilder::new: {e:?}")))?;
    builder
        .options(flags)
        .threads(threads)
        // Bulk-fetch the only metadata FileItem needs; zlob never stats more.
        .metadata(WalkMetadata::SIZE | WalkMetadata::MTIME);

    let extra_ignore = &ignore_options.extra_ignore;
    let defaults = if use_non_git_defaults {
        IGNORED_DIRS
    } else {
        &[]
    };
    if !defaults.is_empty() || !extra_ignore.is_empty() {
        let rules: Vec<_> = defaults
            .iter()
            .copied()
            .chain(extra_ignore.iter().map(String::as_str))
            .collect();
        builder
            .extra_ignore(&rules)
            .map_err(|e| crate::Error::WalkFailed(format!("invalid extra ignore rules: {e:?}")))?;
    }

    let collected: Vec<Mutex<WorkerFiles>> = (0..builder.max_workers())
        .map(|_| Mutex::default())
        .collect();
    synced_files_count.store(0, Ordering::Relaxed);

    // zlob already excludes .git during traversal.
    let extra_metadata = backend
        .map(|backend| backend.metadata_dir_name())
        .filter(|name| *name != ".git");
    let outcome = match builder.run(|entry| {
        if extra_metadata.is_some_and(|name| {
            entry
                .path()
                .components()
                .any(|component| component.as_os_str() == name)
        }) {
            return WalkState::Continue;
        }
        let collected = &collected[entry.worker_id()];
        if ignore_options.disable_git && entry.path().file_name().is_some_and(|name| name == ".git")
        {
            return WalkState::SkipDir;
        }
        if let Some(scope) = scope {
            let path = entry.path();
            if scope.starts_with(path) {
                return WalkState::Continue;
            }
            if !path.starts_with(scope) {
                return WalkState::SkipDir;
            }
        }

        // Followed links keep the Symlink kind and lstat metadata, so stat
        // the target to index the ones resolving to files (#912).
        let target = if entry.is_file() {
            None
        } else if follow_symlinks && entry.is_symlink() {
            match std::fs::metadata(entry.path()) {
                Ok(meta) if meta.is_file() => Some(meta),
                _ => return WalkState::Continue,
            }
        } else {
            // unlike ripgrep walker zlob doesnt show .git files
            if entry.is_dir() {
                let relative_path = entry.relative_path_lossy();
                if !relative_path.is_empty() {
                    let mut relative_path = match relative_path {
                        Cow::Borrowed(path) => {
                            let mut relative_path = String::with_capacity(path.len() + 1);
                            relative_path.push_str(path);
                            relative_path
                        }
                        Cow::Owned(path) => path,
                    };
                    relative_path.push('/');
                    if !fits_path_buffer(&relative_path) {
                        return WalkState::SkipDir;
                    }
                    collected.lock().dirs.push(relative_path);
                }
            }

            return WalkState::Continue;
        };

        // Lossy pair: the offset must index the decoded string, not the raw
        // bytes, or it lands inside a U+FFFD on invalid-UTF-8 names (#799).
        let basename_offset = entry.basename_offset_in_relative_lossy();
        // zlob emits '/'-separated relative paths, which is fff's canonical
        // internal form on every platform — store them verbatim.
        let relative_path = entry.relative_path_lossy().into_owned();
        if !fits_path_buffer(&relative_path) {
            return WalkState::Continue;
        }

        // `basename()` returns `&str` for files only.
        let basename = match target {
            None => entry.basename().unwrap_or(""),
            Some(_) => &relative_path[basename_offset..],
        };
        if basename == ".git" {
            return WalkState::Continue;
        }
        let is_binary = is_known_binary_extension_basename(basename)
            && (!is_ambiguous_binary_name(basename) || starts_with_binary_content(entry.path()));

        let (size, modified) = match target {
            Some(meta) => (
                meta.len(),
                meta.modified()
                    .ok()
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs()),
            ),
            // zlob reports mtime in ns since the Unix epoch; FileItem wants secs.
            None => (
                entry.size().unwrap_or(0),
                entry
                    .modified_ns()
                    .map(|ns| (ns / 1_000_000_000).max(0) as u64)
                    .unwrap_or(0),
            ),
        };

        let mut item = FileItem::new_raw(basename_offset as u16, size, modified, None, is_binary);
        item.mark_definition_language(basename);

        let mut guard = collected.lock();
        guard.pairs.push((item, relative_path));
        let n = guard.pairs.len();
        drop(guard);

        if n.is_multiple_of(PROGRESS_STEP) {
            synced_files_count.fetch_add(PROGRESS_STEP, Ordering::Relaxed);
        }

        WalkState::Continue
    }) {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::error!(?e, "zlob walk failed");
            return Err(crate::Error::WalkFailed(format!("{e:?}")));
        }
    };

    let collected: Vec<_> = collected.into_iter().map(Mutex::into_inner).collect();
    let mut pairs = Vec::with_capacity(collected.iter().map(|shard| shard.pairs.len()).sum());
    let mut dirs = Vec::with_capacity(collected.iter().map(|shard| shard.dirs.len()).sum());
    for mut shard in collected {
        pairs.append(&mut shard.pairs);
        dirs.append(&mut shard.dirs);
    }
    // Always report the exact final total regardless of the last step.
    synced_files_count.store(pairs.len(), Ordering::Relaxed);

    let ignore_rules =
        (use_non_git_defaults || outcome.rules().is_some()).then_some(WalkIgnoreRules {
            inner: outcome,
            skip_hidden: use_non_git_defaults,
        });

    Ok(WalkOutput {
        pairs,
        dirs,
        ignore_rules,
    })
}
