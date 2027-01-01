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
            .open_for_search(arena, base_path, base_dir, &mut [0; PATH_BUF_SIZE])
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
        let file = if follow_symlinks {
            self.open_for_search(arena, base_path, base_dir, &mut [0; PATH_BUF_SIZE])?
        } else {
            self.open_without_symlinks(arena, base_path, base_dir)?
        };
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
        #[cfg_attr(not(unix), allow(unused_variables))] base_dir: Option<&std::fs::File>,
        path_buf: &mut [u8; PATH_BUF_SIZE],
    ) -> Option<std::fs::File> {
        #[cfg(unix)]
        if let Some(dir) = base_dir
            && usize::from(self.byte_len) < path_buf.len()
        {
            let path = self.write_relative_cstr(arena, path_buf)?;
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
    ) -> Option<std::fs::File> {
        let mut buf = [0; PATH_BUF_SIZE];
        let len = self.write_relative_cstr(arena, &mut buf)?.to_bytes().len();
        let root;
        let root = match base_dir {
            Some(dir) => dir,
            None => {
                use std::os::unix::fs::OpenOptionsExt;
                root = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | DIRECTORY_SEARCH)
                    .open(base_path)
                    .ok()?;
                &root
            }
        };
        let mut parent = None;
        let mut start = 0;
        while let Some(next) = memchr::memchr(b'/', &buf[start..len]) {
            let end = start + next;
            buf[end] = 0;
            let component = std::ffi::CStr::from_bytes_with_nul(&buf[start..=end]).ok()?;
            parent = Some(open_file_at(
                parent.as_ref().unwrap_or(root),
                component,
                libc::O_DIRECTORY | libc::O_NOFOLLOW | DIRECTORY_SEARCH,
            )?);
            start = end + 1;
        }
        let filename = std::ffi::CStr::from_bytes_with_nul(&buf[start..=len]).ok()?;
        open_file_at(parent.as_ref().unwrap_or(root), filename, libc::O_NOFOLLOW)
    }

    #[cfg(windows)]
    fn open_without_symlinks(
        &self,
        arena: ArenaView,
        base_path: &Path,
        _: Option<&std::fs::File>,
    ) -> Option<std::fs::File> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_SHARE_READ: u32 = 1;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

        let mut buf = [0; PATH_BUF_SIZE];
        let relative = self.read_to_buf(arena, &mut buf);
        let mut components = relative.split('/').peekable();
        let mut path = std::fs::canonicalize(base_path).ok()?;
        let mut parents = smallvec::SmallVec::<[std::fs::File; 8]>::new();
        while let Some(component) = components.next() {
            if component.contains(':') || component.ends_with(['.', ' ']) {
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
fn open_file_at(
    dir: &std::fs::File,
    path: &std::ffi::CStr,
    flags: libc::c_int,
) -> Option<std::fs::File> {
    use rustix::fs::{Mode, OFlags, openat};
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::from_bits_retain(flags as _);
    rustix::io::retry_on_intr(|| openat(dir, path, flags, Mode::empty()))
        .ok()
        .map(std::fs::File::from)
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
    path: &Path,
    chunk: &mut [u8],
    #[cfg_attr(not(unix), allow(unused_variables))] scan: Option<&mut ScanFile>,
) -> bool {
    let Ok(file) = open_read_only(path) else {
        tracing::error!(path = ?path.display(), "Failed to open indexed file");
        return false;
    };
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
            Ok(n) => n,
            Err(e) => {
                tracing::error!(?e, "Failed to read file chunk");
                return false;
            }
        };
        if n == 0 {
            break;
        }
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
    use std::fs::File;

    #[cfg(unix)]
    #[test]
    fn binary_detection_does_not_wait_for_a_fifo_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(!is_binary(&path, &mut [0; 16], None));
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
        }
    }
}
