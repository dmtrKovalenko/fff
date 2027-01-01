#[cfg(any(feature = "gitoxide", feature = "libgit2"))]
use ahash::AHashMap;
#[cfg(feature = "libgit2")]
use git2::{DiffOptions, Oid, Repository};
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
        changed_paths: impl FnMut(T) -> Option<Vec<String>>,
    ) -> AHashMap<String, i16> {
        const MAX_COMMITS: usize = 128;
        let limit = self.max_commits.min(MAX_COMMITS);
        // Bound the walk even if most commits are merges or bulk changes.
        let mut scores = AHashMap::new();
        let mut qualifying = 0;
        for paths in history
            .take((limit * 5).max(64))
            .filter_map(changed_paths)
            .filter(|paths| paths.len() <= self.max_files_per_commit)
            .take(limit)
        {
            qualifying += 1;
            for path in paths {
                let score = scores.entry(path).or_insert(0i16);
                *score = score.saturating_add(1);
            }
        }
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

    // On a feature branch, stop at the common ancestor with the default branch.
    if let Some((base_branch, base)) = resolve_base_branch(repo)
        && head_branch.as_deref() != Some(base_branch.as_str())
        && let Ok(merge_base) = repo.merge_base(head, base)
        && merge_base != head
    {
        let _ = revwalk.hide(merge_base);
    }

    let mut parent: Option<git2::Tree<'_>> = None;
    Some(config.score_commits(revwalk, |oid| {
        let commit = repo.find_commit(oid.ok()?).ok()?;
        if commit.parent_count() > 1 {
            return None;
        }
        // The next commit often reuses this diff's parent tree. Walks can also switch branches.
        let tree = parent
            .take()
            .filter(|tree| tree.id() == commit.tree_id())
            .or_else(|| commit.tree().ok())?;
        parent = commit.parent(0).ok().and_then(|p| p.tree().ok());
        if subdir.is_none()
            && let Some(paths) =
                changed_paths(repo, parent.as_ref(), &tree, config.max_files_per_commit)
        {
            return Some(paths);
        }
        // Keep libgit2's pathspec, submodule and mode-change rules.
        let mut options = DiffOptions::new();
        if let Some(subdir) = subdir.as_deref() {
            options.pathspec(subdir);
        }
        let diff = repo
            .diff_tree_to_tree(parent.as_ref(), Some(&tree), Some(&mut options))
            .ok()?;
        let deltas = diff.deltas();
        if deltas.len() > config.max_files_per_commit {
            return None;
        }
        Some(
            deltas
                .filter_map(|delta| {
                    let bytes = delta
                        .new_file()
                        .path_bytes()
                        .or_else(|| delta.old_file().path_bytes())?;
                    let path = String::from_utf8_lossy(bytes);
                    crate::path_utils::path_in_base(&path, subdir.as_deref()).map(str::to_owned)
                })
                .collect(),
        )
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

#[cfg(feature = "libgit2")]
fn changed_paths<'repo>(
    repo: &'repo Repository,
    parent: Option<&git2::Tree<'repo>>,
    tree: &git2::Tree<'repo>,
    limit: usize,
) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    let mut pending = Vec::new();
    let open = |id: Option<Oid>| id.map(|id| repo.find_tree(id)).transpose().ok();
    let mut current = (String::new(), parent.cloned(), Some(tree.clone()));
    loop {
        let (prefix, before, after) = current;
        let mut left = before.iter().flatten().peekable();
        let mut right = after.iter().flatten().peekable();
        // Git sorts tree entries by name. Take the earlier entry or both entries for a common name.
        while left.peek().is_some() || right.peek().is_some() {
            let old = left.next_if(|l| right.peek().is_none_or(|r| l <= r));
            let new = right.next_if(|r| old.as_ref().is_none_or(|l| l == r));
            if let (Some(a), Some(b)) = (&old, &new) {
                if a.filemode() != b.filemode() {
                    return None;
                }
                // Matching tree IDs let us skip entire unchanged directories.
                if a.id() == b.id() {
                    continue;
                }
            }
            let entry = new.as_ref().or(old.as_ref())?;
            let mut path = prefix.clone();
            path.push_str(&String::from_utf8_lossy(entry.name_bytes()));
            match entry.kind()? {
                git2::ObjectType::Tree => {
                    path.push('/');
                    pending.push((path, old.map(|e| e.id()), new.map(|e| e.id())));
                }
                git2::ObjectType::Blob => {
                    paths.push(path);
                    if paths.len() > limit {
                        return Some(paths);
                    }
                }
                _ => return None,
            }
        }
        let Some((path, old, new)) = pending.pop() else {
            return Some(paths);
        };
        current = (path, open(old)?, open(new)?);
    }
}

#[cfg(all(test, any(feature = "libgit2", feature = "gitoxide")))]
mod tests {
    use super::*;

    #[test]
    fn recency_bounds_both_the_walk_and_the_number_of_qualifying_commits() {
        for (max_commits, window, count) in [(1, 64, 1), (20, 100, 20), (usize::MAX, 640, 128)] {
            let config = GitRecencyConfig {
                max_commits,
                max_files_per_commit: 1,
                ..Default::default()
            };
            let history = 0..1000;
            let scores = config.score_commits(history.clone(), |i| match i {
                0 => Some(vec!["a".into(), "b".into()]),
                _ if i + 1 < window => None,
                _ => Some(vec![i.to_string()]),
            });
            assert_eq!(scores.len(), 1);
            assert_eq!(scores[&(window - 1).to_string()], 1);
            let scores = config.score_commits(history, |_| Some(vec!["a".into()]));
            assert_eq!(scores["a"], count);
        }
    }

    #[cfg(feature = "libgit2")]
    #[test]
    fn recency_excludes_shared_history_only_after_the_branch_diverges() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        repo.set_head("refs/heads/trunk").unwrap();
        repo.config()
            .unwrap()
            .set_str("init.defaultBranch", "trunk")
            .unwrap();
        let root = repo.workdir().unwrap();
        let config = GitRecencyConfig::default();
        let scores = || compute_git_recency(&repo, &config, root).unwrap();
        let author = git2::Signature::now("Test", "test@example.invalid").unwrap();
        let mut builder = repo.treebuilder(None).unwrap();
        let blob = repo.blob(b"content").unwrap();
        builder.insert("base", blob, 0o100644).unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let id = repo
            .commit(Some("HEAD"), &author, &author, "base", &tree, &[])
            .unwrap();
        let base = repo.find_commit(id).unwrap();
        repo.branch("topic", &base, false).unwrap();
        repo.set_head("refs/heads/topic").unwrap();
        assert_eq!(scores()["base"], 1);

        builder.insert("dir", tree.id(), 0o040000).unwrap();
        let next = repo.find_tree(builder.write().unwrap()).unwrap();
        repo.commit(Some("HEAD"), &author, &author, "edit", &next, &[&base])
            .unwrap();
        let scores = scores();
        assert_eq!(scores.len(), 1);
        assert_eq!(scores["dir/base"], 1);
        assert_eq!(
            changed_paths(&repo, Some(&tree), &next, 1).unwrap(),
            ["dir/base"]
        );
        assert_eq!(changed_paths(&repo, None, &next, 0).unwrap().len(), 1);
    }
}
