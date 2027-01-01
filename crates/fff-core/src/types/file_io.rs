use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
#[cfg(unix)]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use crate::constants::{MAX_FFFILE_SIZE, MAX_INDEXABLE_FILE_SIZE, PATH_BUF_SIZE};
use crate::simd_path::{ArenaPtr, ChunkedString};

// The worker owns these records. Only the immutable path store is shared with the picker.
pub(crate) struct ScanFile {
    pub path: ChunkedString,
    pub size: u64,
    pub needs_stat: bool,
    pub detected_binary: bool,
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
                needs_stat: file.size_needs_stat(),
                detected_binary: false,
            })
            .collect()
    }

    pub fn read_for_index<'a>(
        &self,
        base_path: &Path,
        arena: ArenaPtr,
        base_dir: Option<&std::fs::File>,
        follow_symlinks: bool,
        buf: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], u64> {
        if self.needs_stat {
            self.path
                .read_current_file(
                    arena,
                    base_path,
                    base_dir,
                    follow_symlinks,
                    MAX_INDEXABLE_FILE_SIZE as u64,
                    buf,
                )
                .ok_or(self.size)?;
            return Ok(buf);
        }

        let mut file = self
            .path
            .open_for_search(arena, base_path, base_dir)
            .ok_or(self.size)?;
        let want = self.size.min(MAX_INDEXABLE_FILE_SIZE as u64) as usize;
        if buf.len() < want {
            buf.resize(want, 0);
        }
        let bytes = &mut buf[..want];
        if file.read_exact(bytes).is_ok() && matches!(file.read(&mut [0]), Ok(0)) {
            return Ok(bytes);
        }
        Err(file.metadata().map_or(self.size, |m| m.len()))
    }
}

impl ChunkedString {
    pub(crate) fn write_absolute_path<'a>(
        &self,
        arena: ArenaPtr,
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
        let len = self.read_to_buf(arena, &mut buf[start..]).len();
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
    fn write_relative_cstr<'a>(
        &self,
        arena: ArenaPtr,
        buf: &'a mut [u8; PATH_BUF_SIZE],
    ) -> Option<&'a std::ffi::CStr> {
        let len = usize::from(self.byte_len);
        if len >= buf.len() {
            return None;
        }
        self.read_to_buf(arena, &mut buf[..len]);
        buf[len] = 0;
        std::ffi::CStr::from_bytes_with_nul(&buf[..=len]).ok()
    }

    pub(crate) fn read_current_file(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        base_dir: Option<&std::fs::File>,
        follow_symlinks: bool,
        limit: u64,
        buf: &mut Vec<u8>,
    ) -> Option<()> {
        let file = if follow_symlinks {
            self.open_for_search(arena, base_path, base_dir)?
        } else {
            self.open_without_symlinks(arena, base_path, base_dir)?
        };
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > limit {
            return None;
        }
        buf.clear();
        file.take(limit.saturating_add(1)).read_to_end(buf).ok()?;
        (buf.len() as u64 <= limit).then_some(())
    }

    pub(crate) fn open_for_search(
        &self,
        arena: ArenaPtr,
        base_path: &Path,
        #[cfg_attr(not(unix), allow(unused_variables))] base_dir: Option<&std::fs::File>,
    ) -> Option<std::fs::File> {
        let mut path_buf = [0u8; PATH_BUF_SIZE];
        #[cfg(unix)]
        if let Some(dir) = base_dir
            && usize::from(self.byte_len) < path_buf.len()
        {
            let path = self.write_relative_cstr(arena, &mut path_buf)?;
            return open_file_at(dir, path, 0);
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        options
            .open(self.write_absolute_path(arena, base_path, &mut path_buf))
            .ok()
    }

    #[cfg(unix)]
    fn open_without_symlinks(
        &self,
        arena: ArenaPtr,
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
        arena: ArenaPtr,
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

pub(crate) fn is_binary(path: &Path, chunk: &mut [u8]) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        tracing::error!(path = ?path.display(), "Failed to open indexed file");
        return false;
    };
    let mut file = file.take(MAX_FFFILE_SIZE);
    loop {
        match file.read(chunk) {
            Ok(0) => return false,
            Ok(n) if super::detect_binary_content(&chunk[..n]) => return true,
            Ok(_) => {}
            Err(e) => {
                tracing::error!(?e, "Failed to read file chunk");
                return false;
            }
        }
    }
}
