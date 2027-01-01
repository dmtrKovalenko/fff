use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
#[cfg(unix)]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use crate::constants::{MAX_FFFILE_SIZE, MAX_INDEXABLE_FILE_SIZE, PATH_BUF_SIZE};
use crate::simd_path::{ArenaView, ChunkedString};

#[cfg(not(windows))]
mod warmup;
#[cfg(not(windows))]
pub(crate) use warmup::Warmup;

// The worker owns these records. Only the immutable path store is shared with the picker.
pub(crate) struct ScanFile {
    pub path: ChunkedString,
    pub size: u64,
    pub modified: u64,
    pub parent: u32,
    pub needs_stat: bool,
    pub detected_binary: bool,
    #[cfg(not(windows))]
    priority: i32,
    #[cfg(not(windows))]
    staged: Option<Box<warmup::Staged>>,
}

impl ScanFile {
    pub fn capture(files: &[super::FileItem]) -> Vec<Self> {
        files
            .iter()
            .map(|file| Self {
                path: file.path.clone(),
                size: if file.is_binary() || file.is_deleted() {
                    0
                } else {
                    file.size
                },
                modified: file.modified,
                parent: file.parent_dir_index,
                needs_stat: file.size_needs_stat(),
                detected_binary: false,
                #[cfg(not(windows))]
                priority: file.total_frecency_score(),
                #[cfg(not(windows))]
                staged: None,
            })
            .collect()
    }

    pub fn has_update(&self) -> bool {
        #[cfg(not(windows))]
        if self.staged.is_some() {
            return true;
        }
        self.detected_binary
    }

    pub fn needs_binary_check(&self) -> bool {
        !self.needs_stat && (1..=MAX_FFFILE_SIZE).contains(&self.size)
    }

    pub fn read_for_index<'a>(
        &'a mut self,
        base_path: &Path,
        arena: ArenaView,
        base_dir: Option<&std::fs::File>,
        follow_symlinks: bool,
        buf: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], u64> {
        if self.needs_stat {
            return self
                .path
                .read_current_file(
                    arena,
                    base_path,
                    base_dir,
                    follow_symlinks,
                    MAX_INDEXABLE_FILE_SIZE as u64,
                    buf,
                )
                .ok_or(self.size);
        }

        let file = self
            .path
            .open_for_search(
                arena,
                base_path,
                base_dir,
                follow_symlinks,
                &mut [0; PATH_BUF_SIZE],
            )
            .ok_or(self.size)?;
        let expected = self.size.min(MAX_INDEXABLE_FILE_SIZE as u64);
        #[cfg(not(windows))]
        let before = self
            .staged
            .as_ref()
            .and_then(|_| super::cache::Stamp::for_file(&file, expected));
        if read_bounded(&file, expected, expected, buf)
            .is_none_or(|bytes| bytes.len() as u64 != expected)
        {
            return Err(file.metadata().map_or(self.size, |m| m.len()));
        }
        #[cfg(not(windows))]
        if let Some(staged) = self.staged.as_deref_mut()
            && let Some(stamp) = before
            && super::cache::Stamp::for_file(&file, expected) == before
        {
            match staged {
                warmup::Staged::File(contents) => {
                    let (_, bytes) =
                        contents.insert((stamp, std::mem::take(buf).into_boxed_slice()));
                    return Ok(bytes);
                }
                #[cfg(unix)]
                warmup::Staged::Blocks { bits, stamp: saved } => {
                    crate::grep::CachedLines::record_blocks(bits, buf, 0);
                    *saved = Some(stamp);
                }
            }
        }
        Ok(buf)
    }
}

impl ChunkedString {
    pub(crate) fn write_absolute_path<'a>(
        &self,
        arena: ArenaView,
        base_path: &Path,
        buf: &'a mut [u8; PATH_BUF_SIZE],
    ) -> Cow<'a, Path> {
        let base = base_path.as_os_str().as_encoded_bytes();
        let sep = !base.is_empty() && !base.ends_with(&[std::path::MAIN_SEPARATOR as u8]);
        let start = base.len() + usize::from(sep);
        if start + usize::from(self.byte_len) > buf.len()
            || (cfg!(not(unix)) && base_path.to_str().is_none())
        {
            let mut relative = String::with_capacity(self.byte_len as usize);
            self.write_to_string(arena, &mut relative);
            #[cfg(windows)]
            let relative = relative.replace('/', "\\");
            return Cow::Owned(base_path.join(relative));
        }
        buf[..base.len()].copy_from_slice(base);
        if sep {
            buf[base.len()] = std::path::MAIN_SEPARATOR as u8;
        }
        let len = self.read_bytes(arena, &mut buf[start..]).len();
        let end = start + len;
        crate::path_utils::nativize_slashes_in_place(&mut buf[start..end]);
        #[cfg(unix)]
        let path = Path::new(OsStr::from_bytes(&buf[..end]));
        #[cfg(not(unix))]
        let path =
            Path::new(std::str::from_utf8(&buf[..end]).expect("UTF-8 base and relative path"));
        Cow::Borrowed(path)
    }

    #[cfg(unix)]
    pub(super) fn write_relative_cstr<'a>(
        &self,
        arena: ArenaView,
        buf: &'a mut [u8; PATH_BUF_SIZE],
    ) -> Option<&'a std::ffi::CStr> {
        let len = usize::from(self.byte_len);
        if len >= buf.len() {
            return None;
        }
        self.read_bytes(arena, buf);
        buf[len] = 0;
        std::ffi::CStr::from_bytes_with_nul(&buf[..=len]).ok()
    }

    pub(super) fn read_current_file<'a>(
        &self,
        arena: ArenaView,
        base_path: &Path,
        base_dir: Option<&std::fs::File>,
        follow_symlinks: bool,
        limit: u64,
        buf: &'a mut Vec<u8>,
    ) -> Option<&'a [u8]> {
        let file = self.open_for_search(
            arena,
            base_path,
            base_dir,
            follow_symlinks,
            &mut [0; PATH_BUF_SIZE],
        )?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > limit {
            return None;
        }
        read_bounded(&file, metadata.len(), limit, buf)
    }

    pub(crate) fn open_for_search(
        &self,
        arena: ArenaView,
        base_path: &Path,
        base_dir: Option<&std::fs::File>,
        follow_symlinks: bool,
        path_buf: &mut [u8; PATH_BUF_SIZE],
    ) -> Option<std::fs::File> {
        if !follow_symlinks {
            return self.open_without_symlinks(arena, base_path, base_dir, path_buf);
        }
        #[cfg(unix)]
        if let Some(dir) = base_dir
            && let Some(path) = self.write_relative_cstr(arena, path_buf)
        {
            return open_file_at(dir, path, 0);
        }
        open_read_only(&self.write_absolute_path(arena, base_path, path_buf)).ok()
    }

    #[cfg(unix)]
    fn open_without_symlinks(
        &self,
        arena: ArenaView,
        base_path: &Path,
        base_dir: Option<&std::fs::File>,
        buf: &mut [u8; PATH_BUF_SIZE],
    ) -> Option<std::fs::File> {
        let path = self.write_relative_cstr(arena, buf)?;
        let root;
        let root = match base_dir {
            Some(dir) => dir,
            None => {
                // OpenOptions masks O_ACCMODE, which includes O_PATH on musl.
                root = open_file_at(
                    rustix::fs::CWD,
                    base_path,
                    libc::O_DIRECTORY | DIRECTORY_SEARCH,
                )?;
                &root
            }
        };
        // Check every component in one lookup. Older kernels can walk directory handles.
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::OFlags;
            use rustix::io::Errno;
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
            match open_beneath(root, path, flags) {
                Ok(file) => return Some(file),
                Err(Errno::NOSYS | Errno::INVAL | Errno::PERM) => {}
                Err(_) => return None,
            }
        }
        #[cfg(target_vendor = "apple")]
        if let Some(file) = open_file_at(root, path, libc::O_NOFOLLOW_ANY) {
            return Some(file);
        }

        open_components(root, path)
    }

    #[cfg(windows)]
    fn open_without_symlinks(
        &self,
        arena: ArenaView,
        base_path: &Path,
        _: Option<&std::fs::File>,
        buf: &mut [u8; PATH_BUF_SIZE],
    ) -> Option<std::fs::File> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_SHARE_READ: u32 = 1;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let relative = self.read_to_buf(arena, buf.get_mut(..usize::from(self.byte_len))?);
        let mut components = relative.split('/').peekable();
        let mut path = std::fs::canonicalize(base_path).ok()?;
        let mut parents = smallvec::SmallVec::<[std::fs::File; 8]>::new();
        while let Some(component) = components.next() {
            if component.is_empty()
                || component.contains([':', '\\'])
                || component.ends_with(['.', ' '])
            {
                return None;
            }
            path.push(component);
            let mut options = std::fs::OpenOptions::new();
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            let is_parent = components.peek().is_some();
            if is_parent {
                // Hold each directory open without write or delete sharing during descent.
                options
                    .access_mode(FILE_READ_ATTRIBUTES)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
            } else {
                options.read(true);
            }
            let file = options.open(&path).ok()?;
            if file.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
            if !is_parent {
                return Some(file);
            }
            parents.push(file);
        }
        None
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const DIRECTORY_SEARCH: libc::c_int = libc::O_PATH;
#[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "netbsd"))]
const DIRECTORY_SEARCH: libc::c_int = libc::O_SEARCH;
#[cfg(all(
    unix,
    not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
const DIRECTORY_SEARCH: libc::c_int = 0;

#[cfg(unix)]
fn open_components(root: &std::fs::File, path: &std::ffi::CStr) -> Option<std::fs::File> {
    let mut parts = path.to_bytes().split(|&b| b == b'/').peekable();
    let mut parent = None;
    loop {
        let part = parts.next()?;
        if part == b".." {
            return None;
        }
        let dir = parent.as_ref().unwrap_or(root);
        if parts.peek().is_none() {
            return open_file_at(dir, part, libc::O_NOFOLLOW);
        }
        let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW | DIRECTORY_SEARCH;
        parent = Some(open_file_at(dir, part, flags)?);
    }
}

#[cfg(unix)]
fn open_file_at(
    dir: impl std::os::fd::AsFd,
    path: impl rustix::path::Arg + Copy,
    flags: libc::c_int,
) -> Option<std::fs::File> {
    use rustix::fs::{Mode, OFlags, openat};
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::from_bits_retain(flags as _);
    rustix::io::retry_on_intr(|| openat(&dir, path, flags, Mode::empty()))
        .ok()
        .map(std::fs::File::from)
}

#[cfg(target_os = "linux")]
fn open_beneath(
    root: &std::fs::File,
    path: impl rustix::path::Arg + Copy,
    flags: rustix::fs::OFlags,
) -> rustix::io::Result<std::fs::File> {
    use rustix::fs::{Mode, ResolveFlags, openat2};
    let resolve = ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH;
    rustix::io::retry_on_intr(|| openat2(root, path, flags, Mode::empty(), resolve)).map(Into::into)
}

#[cfg(target_os = "linux")]
pub(super) fn stat_without_symlinks(
    root: &std::fs::File,
    path: &std::ffi::CStr,
    parent: &mut Option<(Box<[u8]>, std::fs::File)>,
) -> rustix::io::Result<rustix::fs::Stat> {
    use rustix::fs::{AtFlags, OFlags, statat};
    let flags = AtFlags::SYMLINK_NOFOLLOW;
    let bytes = path.to_bytes();
    let Some(slash) = memchr::memrchr(b'/', bytes) else {
        return statat(root, path, flags);
    };
    // NOFOLLOW protects only the last component. Pin the parent for adjacent files in this search.
    let name = &bytes[..slash];
    let leaf = &path[slash + 1..];
    if let Some((saved, dir)) = parent
        && saved.as_ref() == name
    {
        return statat(dir, leaf, flags);
    }
    let dir = open_beneath(
        root,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
    )?;
    let stat = statat(&dir, leaf, flags);
    *parent = Some((name.into(), dir));
    stat
}

pub(crate) fn open_read_only(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A regular file may have been replaced with a FIFO since the scan.
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

pub(crate) fn is_binary(
    file: std::fs::File,
    chunk: &mut [u8],
    #[cfg_attr(not(unix), allow(unused_variables))] scan: Option<&mut ScanFile>,
) -> bool {
    #[cfg(unix)]
    let mut blocks = scan.and_then(|s| {
        let warmup::Staged::Blocks { bits, stamp } = s.staged.as_deref_mut()? else {
            return None;
        };
        *stamp = None;
        let before = super::cache::Stamp::for_file(&file, s.size)?;
        Some((bits, stamp, before, s.size))
    });
    #[cfg(unix)]
    let mut last = 0;
    let mut stream = file.take(MAX_FFFILE_SIZE);
    loop {
        let n = match stream.read(chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                tracing::error!(?e, "Failed to read file chunk");
                return false;
            }
        };
        if super::detect_binary_content(&chunk[..n]) {
            return true;
        }
        #[cfg(unix)]
        if let Some((bits, _, _, size)) = &mut blocks {
            let end = MAX_FFFILE_SIZE - stream.limit();
            // A short read split a pair. Only the binary check can continue.
            if !end.is_multiple_of(2) && end < *size {
                blocks = None;
            } else {
                last = crate::grep::CachedLines::record_blocks(bits, &chunk[..n], last);
            }
        }
    }
    #[cfg(unix)]
    if let Some((_, stamp, before, size)) = blocks
        && MAX_FFFILE_SIZE - stream.limit() == size
        && super::cache::Stamp::for_file(stream.get_ref(), size) == Some(before)
    {
        *stamp = Some(before);
    }
    false
}

pub(crate) fn read_bounded<'a>(
    file: &std::fs::File,
    expected: u64,
    limit: u64,
    buf: &'a mut Vec<u8>,
) -> Option<&'a [u8]> {
    debug_assert!(expected <= limit);
    buf.clear();
    buf.try_reserve(usize::try_from(expected).ok()?.checked_add(1)?)
        .ok()?;
    let max = limit.saturating_add(1);
    #[cfg(unix)]
    if buf.capacity() as u64 <= max {
        // A direct read into spare capacity skips zeroing and exposes only initialized bytes.
        rustix::io::retry_on_intr(|| rustix::io::read(file, rustix::buffer::spare_capacity(buf)))
            .ok()?;
    }
    // Only EOF confirms the size. A short read can end exactly at the expected length.
    file.take(max - buf.len() as u64).read_to_end(buf).ok()?;
    (!buf.is_empty() && buf.len() as u64 <= limit).then_some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FileItem;
    use std::fs::File;

    #[test]
    fn scan_only_checks_live_text_with_a_known_size_in_range() {
        let item = |size| FileItem::new_raw(0, size, 0, None, false);
        let mut files = [
            item(1),
            item(MAX_FFFILE_SIZE),
            item(MAX_FFFILE_SIZE + 1),
            item(0),
            item(1),
            item(1),
            item(1),
        ];
        files[4].set_binary(true);
        files[5].set_deleted(true);
        files[6].set_size_needs_stat(true);
        let scan = ScanFile::capture(&files);
        assert_eq!(scan.len(), files.len());
        assert!(scan[..2].iter().all(ScanFile::needs_binary_check));
        assert!(!scan[2..].iter().any(ScanFile::needs_binary_check));
        assert_eq!((scan[4].size, scan[5].size), (0, 0));
        assert!(!scan.iter().any(ScanFile::has_update));
    }

    #[test]
    fn absolute_paths_use_the_full_buffer_before_allocating() {
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let name = "é.txt";
        let file = store.add_file_immediate(name, 0);
        let fit = "x".repeat(PATH_BUF_SIZE - name.len() - 1);
        let longer = format!("{fit}x");
        let trailing = format!("root{}", std::path::MAIN_SEPARATOR);
        let mut buf = [0; PATH_BUF_SIZE];
        for base in ["", "root", &trailing, &fit, &longer] {
            let expected = Path::new(base).join(name);
            let actual = file.write_absolute_path(store.as_arena_ptr(), Path::new(base), &mut buf);
            assert_eq!(actual.as_os_str(), expected.as_os_str());
            assert_eq!(matches!(actual, Cow::Borrowed(_)), base != longer);
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_paths_preserve_base_bytes_and_reserve_the_final_nul() {
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let mut buf = [0xff; PATH_BUF_SIZE];
        let file = store.add_file_immediate("é.txt", 0);
        let base = Path::new(OsStr::from_bytes(b"foo\xff"));
        let path = file.write_absolute_path(store.as_arena_ptr(), base, &mut buf);
        assert_eq!(path, base.join("é.txt"));
        assert!(matches!(path, Cow::Borrowed(_)));

        let fit = "x".repeat(PATH_BUF_SIZE - 1);
        let file = store.add_file_immediate(&fit, 0);
        let path = file.write_relative_cstr(store.as_arena_ptr(), &mut buf);
        assert_eq!(path.unwrap().to_bytes(), fit.as_bytes());
        for invalid in [&format!("{fit}x"), "a\0b"] {
            let file = store.add_file_immediate(invalid, 0);
            assert!(
                file.write_relative_cstr(store.as_arena_ptr(), &mut buf)
                    .is_none()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn reads_stay_relative_to_the_open_directory_after_a_rename() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("file"), b"old").unwrap();
        let dir = File::open(&base).unwrap();
        std::fs::rename(&base, root.path().join("moved")).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("file"), b"new").unwrap();

        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let file = store.add_file_immediate("file", 0);
        let arena = store.as_arena_ptr();
        let mut buf = Vec::new();
        for follow in [false, true] {
            let pinned = file.read_current_file(arena, &base, Some(&dir), follow, 3, &mut buf);
            assert_eq!(pinned, Some(&b"old"[..]));
            let current = file.read_current_file(arena, &base, None, follow, 3, &mut buf);
            assert_eq!(current, Some(&b"new"[..]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn component_walk_rejects_parent_and_leaf_symlinks() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/b");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("data"), b"ok").unwrap();
        symlink("b", root.path().join("a/link")).unwrap();
        symlink("data", dir.join("link")).unwrap();
        let base = File::open(root.path()).unwrap();
        let file = open_components(&base, c"a/b/data").unwrap();
        assert_eq!(std::io::read_to_string(file).unwrap(), "ok");
        for path in [
            c"a/link/data",
            c"a/b/link",
            c"a/../a/b/data",
            c"..",
            c"/a/b/data",
        ] {
            assert!(open_components(&base, path).is_none());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cached_parent_is_reused_only_for_its_own_children() {
        use rustix::fs::{OFlags, fcntl_getfl};
        use rustix::io::{Errno, FdFlags, fcntl_getfd};
        let root = tempfile::tempdir().unwrap();
        for (name, len) in [("one", 3), ("two", 5)] {
            let path = root.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("data"), vec![0; len]).unwrap();
        }
        let dir = File::open(root.path()).unwrap();
        let mut parent = None;
        let first = stat_without_symlinks(&dir, c"one/data", &mut parent);
        if matches!(first, Err(Errno::NOSYS | Errno::INVAL | Errno::PERM)) {
            return;
        }
        assert_eq!(first.unwrap().st_size, 3);
        let (name, pinned) = parent.as_ref().unwrap();
        assert_eq!(name.as_ref(), b"one");
        let flags = fcntl_getfl(pinned).unwrap();
        assert!(flags.contains(OFlags::PATH | OFlags::DIRECTORY));
        assert!(fcntl_getfd(pinned).unwrap().contains(FdFlags::CLOEXEC));
        std::fs::rename(root.path().join("one"), root.path().join("moved")).unwrap();
        std::fs::write(root.path().join("moved/next"), b"1234").unwrap();
        let sibling = stat_without_symlinks(&dir, c"one/next", &mut parent).unwrap();
        assert_eq!(sibling.st_size, 4);
        let other = stat_without_symlinks(&dir, c"two/data", &mut parent).unwrap();
        assert_eq!(other.st_size, 5);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn known_paths_do_not_require_listing_the_parent() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("base");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("file"), b"ok").unwrap();
        let dir = File::open(root.path()).unwrap();
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let file = store.add_file_immediate("file", 0);
        let mut buf = Vec::new();

        let original = base.metadata().unwrap().permissions();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o100)).unwrap();
        let direct = file.read_current_file(store.as_arena_ptr(), &base, None, false, 2, &mut buf);
        let fallback = open_components(&dir, c"base/file");
        std::fs::set_permissions(&base, original).unwrap();
        assert_eq!(direct, Some(&b"ok"[..]));
        assert_eq!(std::io::read_to_string(fallback.unwrap()).unwrap(), "ok");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn search_handles_are_nonblocking_and_close_on_exec() {
        use rustix::fs::{OFlags, fcntl_getfl};
        use rustix::io::{FdFlags, fcntl_getfd};
        let root = tempfile::tempdir().unwrap();
        let dir = File::open(root.path()).unwrap();
        std::fs::write(root.path().join("file"), b"ok").unwrap();
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let file = store.add_file_immediate("file", 0);
        for follow in [false, true] {
            let handle = file
                .open_for_search(
                    store.as_arena_ptr(),
                    root.path(),
                    Some(&dir),
                    follow,
                    &mut [0; PATH_BUF_SIZE],
                )
                .unwrap();
            assert!(fcntl_getfl(&handle).unwrap().contains(OFlags::NONBLOCK));
            assert!(fcntl_getfd(&handle).unwrap().contains(FdFlags::CLOEXEC));
        }
    }

    #[cfg(unix)]
    #[test]
    fn binary_detection_does_not_wait_for_a_fifo_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(!is_binary(
            open_read_only(&path).unwrap(),
            &mut [0; 16],
            None
        ));
    }

    #[test]
    fn bounded_reads_handle_growth_shrinkage_and_reused_buffers() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("test");
        std::fs::write(&path, b"abcdef").unwrap();
        for mut buf in [Vec::new(), vec![0xff; 512]] {
            for expected in [1, 5, 6, 16] {
                let file = File::open(&path).unwrap();
                assert_eq!(
                    read_bounded(&file, expected, 16, &mut buf),
                    Some(&b"abcdef"[..])
                );
            }
            let file = File::open(&path).unwrap();
            assert!(read_bounded(&file, 4, 5, &mut buf).is_none());
            let file = File::open(&path).unwrap();
            assert_eq!(read_bounded(&file, 0, 6, &mut buf), Some(&b"abcdef"[..]));
        }
        std::fs::write(&path, [b'x'; 32]).unwrap();
        for capacity in [8, 512] {
            let file = File::open(&path).unwrap();
            let mut buf = Vec::with_capacity(capacity);
            assert!(read_bounded(&file, 4, 7, &mut buf).is_none());
            assert_eq!(buf.len(), 8, "stop after the first byte over the limit");
        }
        std::fs::write(&path, []).unwrap();
        let file = File::open(&path).unwrap();
        assert!(read_bounded(&file, 6, 6, &mut vec![0xff; 6]).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn component_walk_rejects_parent_segments_and_stream_names() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/b");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("data"), b"ok").unwrap();
        let mut store = crate::simd_path::ChunkedPathStoreBuilder::new(1);
        let mut buf = [0; PATH_BUF_SIZE];
        let mut open = |path: &str| {
            let file = store.add_file_immediate(path, 0);
            file.open_without_symlinks(store.as_arena_ptr(), root.path(), None, &mut buf)
        };
        let file = open("a/b/data").unwrap();
        assert_eq!(std::io::read_to_string(file).unwrap(), "ok");
        for path in [
            "a/../a/b/data",
            "a/./b/data",
            "a/b/data::$DATA",
            "a/b/data.",
            "a/b/data ",
            r"a\b\data",
            r"a\..\a\b\data",
            "/a/b/data",
            "a//b/data",
        ] {
            assert!(open(path).is_none(), "{path}");
        }
    }
}
