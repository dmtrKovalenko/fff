use smallvec::SmallVec;
use std::path::{Component, Path, PathBuf};

#[cfg(windows)]
pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

#[cfg(not(windows))]
pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// The index stores relative paths with `/` on every platform. These helpers
/// convert between that canonical form and the OS-native separator, and are
/// no-ops on non-Windows where `/` is already native.

/// Fold a relative path to the canonical `/` form (no-op off Windows).
#[cfg(windows)]
pub fn to_canonical_slashes(rel: &str) -> std::borrow::Cow<'_, str> {
    if rel.contains('\\') {
        std::borrow::Cow::Owned(rel.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(rel)
    }
}

#[cfg(not(windows))]
#[inline]
pub fn to_canonical_slashes(rel: &str) -> std::borrow::Cow<'_, str> {
    std::borrow::Cow::Borrowed(rel)
}

/// Rewrite canonical `/` bytes to the OS-native separator in place (no-op off
/// Windows). Used at OS/state boundaries (absolute-path reconstruction).
#[cfg(windows)]
#[inline]
pub fn nativize_slashes_in_place(bytes: &mut [u8]) {
    for b in bytes {
        if *b == b'/' {
            *b = b'\\';
        }
    }
}

#[cfg(not(windows))]
#[inline]
pub fn nativize_slashes_in_place(_bytes: &mut [u8]) {}

/// Git requires a normalized forward-slashed paths on windows
#[cfg(windows)]
pub fn normalize(path: PathBuf) -> PathBuf {
    let as_str = path.to_string_lossy();
    let with_backslashes: String = as_str.replace('/', "\\");
    let buf = PathBuf::from(with_backslashes);
    dunce::canonicalize(&buf).unwrap_or(buf)
}

#[cfg(not(windows))]
pub fn normalize(path: PathBuf) -> PathBuf {
    path
}

#[cfg(windows)]
pub fn expand_tilde(path: &str) -> PathBuf {
    return PathBuf::from(path);
}

#[cfg(not(windows))]
pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(stripped) = path.strip_prefix("~/")
        && let Some(home_dir) = dirs::home_dir()
    {
        return home_dir.join(stripped);
    }

    PathBuf::from(path)
}

/// Calculate the directory proximity penalty without allocating.
/// `candidate_dir` may include a trailing separator.
pub fn calculate_distance_penalty(current_file: Option<&str>, candidate_dir: &str) -> i32 {
    let Some(dir) = current_file.and_then(|path| Path::new(path).parent()) else {
        return 0;
    };
    if dir.as_os_str() == candidate_dir {
        return 0;
    }
    component_penalty(dir.components(), candidate_dir)
}

pub(crate) struct DirectoryDistance<'a>(SmallVec<[Component<'a>; 8]>);

impl<'a> DirectoryDistance<'a> {
    pub(crate) fn new(current_file: &'a str) -> Self {
        let directory = Path::new(current_file).parent().unwrap_or(Path::new(""));
        Self(directory.components().collect())
    }

    pub(crate) fn penalty(&self, candidate_dir: &str) -> i32 {
        component_penalty(self.0.iter().copied(), candidate_dir)
    }
}

fn component_penalty<'a>(current: impl Iterator<Item = Component<'a>>, candidate_dir: &str) -> i32 {
    let mut other = Path::new(candidate_dir).components();
    let distance = current
        .skip_while(|&part| Some(part) == other.next())
        .take(20)
        .count();
    -(distance as i32)
}

pub(crate) fn path_in_base<'a>(path: &'a str, subdir: Option<&str>) -> Option<&'a str> {
    match subdir {
        Some(prefix) => path.strip_prefix(prefix)?.strip_prefix('/'),
        None => Some(path),
    }
}

// Lossy decoding can expand names. Leave room for the terminator used by file reads.
pub(crate) fn fits_path_buffer(relative: &str) -> bool {
    relative.len() < crate::constants::PATH_BUF_SIZE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_counts_components_outside_the_common_prefix() {
        let paths = [
            "",
            "/",
            "main.rs",
            "./main.rs",
            "src/lib.rs",
            "src/./lib.rs",
            "src//nested/lib.rs",
            "src/../other/lib.rs",
            "/src/nested/lib.rs",
            "目录/é/lib.rs",
            "C:\\src\\nested\\lib.rs",
            "\\\\server\\share\\lib.rs",
        ];
        for current in paths {
            let dir = Path::new(current).parent().unwrap_or(Path::new(""));
            let parts: Vec<_> = dir.components().collect();
            let distance = DirectoryDistance::new(current);
            for candidate in paths {
                let target: Vec<_> = Path::new(candidate).components().collect();
                let mut prefix = parts.as_slice();
                while !target.starts_with(prefix) {
                    prefix = &prefix[..prefix.len() - 1];
                }
                let expected = -((parts.len() - prefix.len()) as i32);
                assert_eq!(
                    calculate_distance_penalty(Some(current), candidate),
                    expected
                );
                assert_eq!(distance.penalty(candidate), expected);
            }
        }
        assert_eq!(
            DirectoryDistance::new(&format!("{}file", "dir/".repeat(40))).penalty("elsewhere/"),
            -20
        );
    }

    #[test]
    #[cfg(not(target_family = "windows"))]
    fn test_calculate_distance_penalty() {
        // candidate_dir is now just the directory portion (with or without trailing /)
        assert_eq!(calculate_distance_penalty(None, "examples/user/test/"), 0);
        // Same directory
        assert_eq!(
            calculate_distance_penalty(Some("examples/user/test/main.rs"), "examples/user/test/"),
            0
        );
        //
        // One level apart
        assert_eq!(
            calculate_distance_penalty(
                Some("examples/user/test/subdir/file.rs"),
                "examples/user/test/"
            ),
            -1
        );
        //
        // Different subdirectories (same parent)
        assert_eq!(
            calculate_distance_penalty(
                Some("examples/user/test/dir1/file.rs"),
                "examples/user/test/dir2/"
            ),
            -1
        );

        assert_eq!(
            calculate_distance_penalty(
                Some("examples/audio-announce/src/lib/audio-announce.rs"),
                "examples/audio-announce/src/"
            ),
            -1
        );

        assert_eq!(
            calculate_distance_penalty(
                Some("examples/audio-announce/src/audio-announce.rs"),
                "examples/pixel/src/"
            ),
            -2
        );

        // Root level files (empty dir)
        assert_eq!(calculate_distance_penalty(Some("main.rs"), ""), 0);
    }

    #[test]
    #[cfg(target_family = "windows")]
    fn distance_penalty_works_on_windows() {
        assert_eq!(
            calculate_distance_penalty(None, "examples\\user\\test\\"),
            0
        );
        // Same directory
        assert_eq!(
            calculate_distance_penalty(
                Some("examples\\user\\test\\main.rs"),
                "examples\\user\\test\\"
            ),
            0
        );
        //
        // One level apart
        assert_eq!(
            calculate_distance_penalty(
                Some("examples\\user\\test\\subdir\\file.rs"),
                "examples\\user\\test\\"
            ),
            -1
        );
    }
}
