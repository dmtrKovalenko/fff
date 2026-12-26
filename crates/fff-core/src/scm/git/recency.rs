#[cfg(any(feature = "gitoxide", feature = "libgit2"))]
use ahash::AHashMap;
#[cfg(feature = "libgit2")]
use git2::{DiffOptions, ObjectType, Oid, Repository};
#[cfg(any(feature = "gitoxide", feature = "libgit2"))]
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct GitRecencyConfig {
    pub enabled: bool,
    pub max_commits: usize,
    pub max_files_per_commit: usize,
}

impl Default for GitRecencyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_commits: 10,
            // Ignore commits that touched every single file in the repo
            max_files_per_commit: 50,
        }
    }
}

#[cfg(any(feature = "gitoxide", feature = "libgit2"))]
impl GitRecencyConfig {
    pub(super) fn score_commits<T>(
        &self,
        history: impl Iterator<Item = T>,
        mut score_commit: impl FnMut(T, &mut AHashMap<String, i16>) -> Option<()>,
    ) -> AHashMap<String, i16> {
        const MAX_COMMITS: usize = 128;
        let limit = self.max_commits.min(MAX_COMMITS);
        // Bound the walk even if most commits are merges or bulk changes.
        let mut scores = AHashMap::new();
        let qualifying = history
            .take((limit * 5).max(64))
            .filter_map(|commit| score_commit(commit, &mut scores))
            .take(limit)
            .count();
        tracing::debug!(
            files_scored = scores.len(),
            commits_analyzed = qualifying,
            "git recency computed"
        );
        scores
    }
}

// Computes per file recency bonuses
#[cfg(feature = "libgit2")]
#[tracing::instrument(skip(repo), level = tracing::Level::DEBUG)]
pub(crate) fn compute_git_recency(
    repo: &Repository,
    config: &GitRecencyConfig,
    base_path: &Path,
) -> Option<AHashMap<String, i16>> {
    if !config.enabled || config.max_commits == 0 {
        return None;
    }

    // Unborn/orphan HEAD: there is no window to compute from.
    let head_ref = repo.head().ok()?;
    let head = head_ref.target()?;
    let head_branch = head_ref.shorthand().ok().map(str::to_owned);

    let subdir = repo
        .workdir()
        .and_then(|root| base_path_within_repo(root, base_path));

    let mut revwalk = repo.revwalk().ok()?;
    revwalk.push(head).ok()?;

    // only if we can resolve default branch (master, main) attempt to use the recency
    if let Some((base_branch, base)) = resolve_base_branch(repo)
        && head_branch.as_deref() != Some(base_branch.as_str())
        && let Ok(merge_base) = repo.merge_base(head, base)
        && merge_base != head
    {
        let _ = revwalk.hide(merge_base);
    }

    Some(config.score_commits(revwalk, |oid, scores| {
        let commit = repo.find_commit(oid.ok()?).ok()?;
        if commit.parent_count() > 1 {
            return None;
        }
        let tree = commit.tree().ok()?;
        let parent = commit.parent(0).ok().and_then(|p| p.tree().ok());
        if parent.as_ref().is_some_and(|p| p.id() == tree.id()) {
            return Some(());
        }
        let mut options = DiffOptions::new();
        if let Some(subdir) = subdir.as_deref() {
            options.pathspec(subdir);
        } else if let Some(parent) = &parent {
            restrict_tree_diff(repo, parent.id(), tree.id(), &mut options);
        }
        let diff = repo
            .diff_tree_to_tree(parent.as_ref(), Some(&tree), Some(&mut options))
            .ok()?;
        let deltas = diff.deltas();
        if deltas.len() > config.max_files_per_commit {
            return None;
        }
        for delta in deltas {
            let Some(bytes) = delta
                .new_file()
                .path_bytes()
                .or_else(|| delta.old_file().path_bytes())
            else {
                continue;
            };
            let path = String::from_utf8_lossy(bytes);
            let Some(path) = crate::path_utils::path_in_base(&path, subdir.as_deref()) else {
                continue;
            };
            if let Some(count) = scores.get_mut(path) {
                *count = count.saturating_add(1);
            } else {
                scores.insert(path.to_owned(), 1);
            }
        }
        Some(())
    }))
}

#[cfg(any(feature = "gitoxide", feature = "libgit2"))]
pub(super) fn base_path_within_repo(root: &Path, base_path: &Path) -> Option<String> {
    let workdir = crate::path_utils::normalize(root.to_path_buf());
    let subdir = base_path.strip_prefix(workdir).ok()?;
    let subdir = crate::path_utils::to_canonical_slashes(&subdir.to_string_lossy()).into_owned();
    (!subdir.is_empty()).then_some(subdir)
}

// The branch feature work is measured against: `origin/HEAD`, else
// `init.defaultBranch` when configured, else `main`, else `master`.
#[cfg(feature = "libgit2")]
fn resolve_base_branch(repo: &Repository) -> Option<(String, Oid)> {
    let remote_head = repo
        .find_reference("refs/remotes/origin/HEAD")
        .ok()
        .and_then(|r| {
            r.symbolic_target()
                .ok()??
                .strip_prefix("refs/remotes/origin/")
                .map(str::to_owned)
        });

    let configured = repo
        .config()
        .and_then(|config| config.get_string("init.defaultBranch"))
        .ok()
        .filter(|name| !name.is_empty());

    remote_head
        .as_deref()
        .into_iter()
        .chain(configured.as_deref())
        .chain(["main", "master"])
        .find_map(|branch| {
            Some((branch.to_owned(), {
                // prefer remote branches
                repo.resolve_reference_from_short_name(&format!("origin/{branch}"))
                    .or_else(|_| repo.resolve_reference_from_short_name(branch))
                    .ok()?
                    .target()
            }?))
        })
}

// libgit2 expands unchanged trees. Narrow the diff only when all changes are in subdirectories.
#[cfg(feature = "libgit2")]
fn restrict_tree_diff(repo: &Repository, old: Oid, new: Oid, options: &mut DiffOptions) {
    let mut pending = vec![(old, new, Vec::new())];
    let mut budget = 64;
    while let Some((old, new, prefix)) = pending.pop() {
        let siblings = pending.len();
        if budget > 0
            && let (Ok(old), Ok(new)) = (repo.find_tree(old), repo.find_tree(new))
            && old.len() == new.len()
        {
            for (a, b) in old.iter().zip(new.iter()) {
                let name = a.name_bytes();
                let aligned = name == b.name_bytes() && a.filemode_raw() == b.filemode_raw();
                if aligned && a.id() == b.id() {
                    continue;
                }
                if !aligned
                    || a.kind() != Some(ObjectType::Tree)
                    || budget == 0
                    || !name
                        .iter()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(c))
                {
                    // A rename, mode change or file edit needs the entire parent.
                    pending.truncate(siblings);
                    break;
                }
                let mut path = prefix.clone();
                path.extend_from_slice(name);
                path.push(b'/');
                pending.push((a.id(), b.id(), path));
                budget -= 1;
            }
        }
        if pending.len() == siblings && !prefix.is_empty() {
            options.disable_pathspec_match(true).pathspec(prefix);
        }
    }
}
