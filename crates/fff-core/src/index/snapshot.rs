use rkyv::{
    Archive, Serialize,
    rancor::Error as ArchiveError,
    ser::{Positional, writer::IoWriter},
    with::InlineAsBox,
};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use crate::constants::PATH_BUF_SIZE;
use crate::error::Error;
use crate::file_picker::is_indexable;
use crate::simd_path::{ChunkedPathStore, ChunkedString, SimdChunk};
use crate::types::{DirItem, FileItem};

const FORMAT: [u8; 8] = *b"FFFRKYV2";

#[derive(Archive, Serialize)]
struct DiskSnapshot<'a> {
    format: [u8; 8],
    layout: u8,
    #[rkyv(with = InlineAsBox)]
    chunks: &'a [SimdChunk],
    #[rkyv(with = InlineAsBox)]
    indices: &'a [u32],
    #[rkyv(with = InlineAsBox)]
    label: &'a str,
    dirs: Vec<DiskPath>,
    files: Vec<DiskFile>,
}

#[derive(Archive, Serialize)]
struct DiskPath {
    index: u32,
    len: u16,
    last_segment: u16,
}

#[derive(Archive, Serialize)]
struct DiskFile {
    size: u64,
    modified: u64,
    parent: u32,
    path: DiskPath,
    binary: bool,
}

/// How the files of a snapshot are ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SnapshotLayout {
    /// Base scan order: indexable files first, each partition sorted by
    /// `(dir, name)`.
    BasePartitioned = 0,
    /// Every file sorted by `(dir, name)`; overlay lookups binary search it.
    Sorted = 1,
    Unsorted = 2,
}

/// Self-contained, immutable copy of one index layer: files, dirs and the arena
/// their paths point into. Round-trips through [`LayerSnapshot::save`].
/// Clones share the immutable path arena. Each destination picker owns its
/// file metadata and resolves paths relative to its own root.
#[derive(Clone)]
pub struct LayerSnapshot {
    pub(crate) label: Option<Box<str>>,
    pub(crate) store: Arc<ChunkedPathStore>,
    /// `parent_dir_index` is local to `dirs`; layer flag bits are clear.
    pub(crate) files: Vec<FileItem>,
    /// Sorted by relative path.
    pub(crate) dirs: Vec<DirItem>,
    pub(crate) layout: SnapshotLayout,
}

impl std::fmt::Debug for LayerSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerSnapshot")
            .field("label", &self.label)
            .field("files", &self.files.len())
            .field("dirs", &self.dirs.len())
            .field("arena_bytes", &self.store.arena_bytes())
            .field("layout", &self.layout)
            .finish()
    }
}

impl LayerSnapshot {
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }

    pub fn arena_bytes(&self) -> usize {
        self.store.arena_bytes()
    }

    pub fn layout(&self) -> SnapshotLayout {
        self.layout
    }

    pub fn relative_paths(&self) -> impl Iterator<Item = String> + '_ {
        let arena = self.store.as_arena_ptr();
        self.files.iter().map(move |f| f.relative_path(arena))
    }

    pub fn dir_paths(&self) -> impl Iterator<Item = String> + '_ {
        let arena = self.store.as_arena_ptr();
        self.dirs.iter().map(move |d| d.relative_path(arena))
    }

    /// Atomically publishes the snapshot at `path`, returning the bytes written.
    /// Readers with the old file open can finish reading that snapshot.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<u64, Error> {
        let path = path.as_ref();
        let io_err = |source| Error::LayerFile {
            path: path.to_path_buf(),
            source,
        };

        let permissions = match std::fs::symlink_metadata(path) {
            Ok(metadata)
                if metadata.file_type().is_file() && !metadata.permissions().readonly() =>
            {
                Some(metadata.permissions())
            }
            Ok(_) => {
                return Err(io_err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "snapshot destination must be a writable regular file",
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(io_err(error)),
        };
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(io_err)?;
        let mut writer = io::BufWriter::with_capacity(1 << 20, temp.as_file_mut());
        let written = self.write_to(&mut writer).map_err(io_err)?;
        writer.flush().map_err(io_err)?;
        drop(writer);
        if let Some(mode) = permissions {
            temp.as_file().set_permissions(mode).map_err(io_err)?;
        }
        temp.as_file().sync_all().map_err(io_err)?;
        // Clear the temporary attribute before publishing. std's rename can replace
        // an open Windows snapshot while its existing readers finish on the old file.
        let source = temp.into_temp_path().keep().map_err(|e| io_err(e.error))?;
        if let Err(error) = std::fs::rename(&source, path) {
            let _ = std::fs::remove_file(source);
            return Err(io_err(error));
        }
        Ok(written)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|source| Error::LayerFile {
            path: path.to_path_buf(),
            source,
        })?;

        Self::from_bytes(&bytes)
    }

    /// Maps the path arena of a saved layer. File and directory metadata remain picker-owned.
    /// # Safety
    /// Keep the file contents immutable until every picker and snapshot using it is dropped.
    /// Publish updates with [`Self::save`] or atomic replacement. In-place writes and truncation are unsafe.
    pub unsafe fn map(path: impl AsRef<Path>) -> Result<Self, Error> {
        // SAFETY: the caller keeps the mapped file immutable.
        let map = unsafe { Self::open_map(path.as_ref()) }?;
        Self::decode(&map, Some(Arc::clone(&map)))
    }

    /// Maps a trusted snapshot without checking paths, parent links, or sort order.
    /// # Safety
    /// Use only intact snapshots saved by this build on this platform. Keep the file
    /// immutable as for [`Self::map`]. Invalid path records can cause undefined behavior.
    pub unsafe fn map_unchecked(path: impl AsRef<Path>) -> Result<Self, Error> {
        // SAFETY: the caller guarantees that the snapshot is valid and immutable.
        let map = unsafe { Self::open_map(path.as_ref()) }?;
        let (data, mut snapshot) = Self::archive(&map, Some(Arc::clone(&map)))?;
        let arena = snapshot.store.as_arena_ptr();
        snapshot.dirs = data
            .dirs
            .iter()
            .map(|dir| {
                let path = disk_path(dir, dir.len.to_native());
                DirItem::new(path, dir.last_segment.to_native())
            })
            .collect();
        let mut scratch = String::new();
        snapshot.files = data
            .files
            .iter()
            .map(|record| {
                let path = disk_path(&record.path, record.path.last_segment.to_native());
                let name = path.filename_str(arena, &mut scratch);
                restore_file(record, path.clone(), name)
            })
            .collect();
        Ok(snapshot)
    }

    unsafe fn open_map(path: &Path) -> Result<Arc<memmap2::Mmap>, Error> {
        let io_err = |source| Error::LayerFile {
            path: path.to_owned(),
            source,
        };
        if cfg!(target_endian = "big") {
            return Err(io_err(io::Error::new(
                io::ErrorKind::Unsupported,
                "mapped layer indices require little-endian words",
            )));
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let file = options.open(path).map_err(io_err)?;
        if !file.metadata().map_err(io_err)?.is_file() {
            return Err(io_err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular index file",
            )));
        }
        // SAFETY: the caller keeps this file immutable for the lifetime of the mapping.
        unsafe { memmap2::Mmap::map(&file) }
            .map(Arc::new)
            .map_err(io_err)
    }

    pub fn write_to<W: Write>(&self, w: W) -> io::Result<u64> {
        let label = self.label.as_deref().unwrap_or_default();
        if label.len() > u16::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot label too long",
            ));
        }
        let packed = self.compact_paths_for_write()?;
        let store = packed.as_ref().unwrap_or(&self.store);
        let mut next = 0;
        let mut path = |p: &ChunkedString, last_segment| {
            let index = if packed.is_some() {
                let start = next;
                next += p.chunk_count() as u32;
                start
            } else {
                p.index_offset()
            };
            DiskPath {
                index,
                len: p.byte_len,
                last_segment,
            }
        };
        let snapshot = DiskSnapshot {
            format: FORMAT,
            layout: self.layout as u8,
            chunks: store.chunks(),
            indices: store.indices(),
            label,
            dirs: self
                .dirs
                .iter()
                .map(|d| path(&d.path, d.last_segment_offset()))
                .collect(),
            files: self
                .files
                .iter()
                .map(|f| DiskFile {
                    size: f.size,
                    modified: f.modified,
                    parent: f.parent_dir_index,
                    path: path(&f.path, f.path.filename_offset),
                    binary: f.is_binary(),
                })
                .collect(),
        };
        let out = rkyv::api::high::to_bytes_in::<_, ArchiveError>(&snapshot, IoWriter::new(w))
            .map_err(io::Error::other)?;
        Ok(out.pos() as u64)
    }

    fn compact_paths_for_write(&self) -> io::Result<Option<ChunkedPathStore>> {
        let paths = self
            .dirs
            .iter()
            .map(|d| &d.path)
            .chain(self.files.iter().map(|f| &f.path));
        // Chunks are shared, but each path appends its own run of indices.
        let words = paths.clone().map(|p| p.chunk_count() as u64).sum::<u64>();
        if words == self.store.indices().len() as u64 {
            return Ok(None);
        }
        if words == 0 {
            return Ok(Some(ChunkedPathStore::empty()));
        }
        let words = u32::try_from(words).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot exceeds format limits",
            )
        })?;
        // Copy only referenced chunks in record order, without decoding or rehashing paths.
        let chunks = self.store.chunks();
        let indices = self.store.indices();
        let mut remap = vec![u32::MAX; chunks.len()];
        let mut live = Vec::with_capacity(chunks.len().min(words as usize));
        let mut packed = Vec::with_capacity(words as usize);
        for path in paths {
            let start = path.index_offset() as usize;
            for &index in &indices[start..start + path.chunk_count()] {
                let slot = &mut remap[index as usize];
                if *slot == u32::MAX {
                    *slot = live.len() as u32;
                    live.push(chunks[index as usize]);
                }
                packed.push(*slot);
            }
        }
        Ok(Some(ChunkedPathStore::from_parts(live, packed)))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.as_ptr().align_offset(16) == 0 {
            return Self::decode(bytes, None);
        }
        let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(bytes.len());
        aligned.extend_from_slice(bytes);
        Self::decode(&aligned, None)
    }

    fn archive(
        bytes: &[u8],
        map: Option<Arc<memmap2::Mmap>>,
    ) -> Result<(&ArchivedDiskSnapshot<'_>, Self), Error> {
        let data = rkyv::access::<ArchivedDiskSnapshot, ArchiveError>(bytes)
            .map_err(|_| Error::LayerFormat("invalid or obsolete snapshot, rebuild the index"))?;
        if data.format != FORMAT || data.label.len() > u16::MAX as usize {
            return Err(Error::LayerFormat("invalid snapshot header"));
        }
        let layout = match data.layout {
            0 => SnapshotLayout::BasePartitioned,
            1 => SnapshotLayout::Sorted,
            2 => SnapshotLayout::Unsorted,
            _ => return Err(Error::LayerFormat("bad layout")),
        };
        let label = (!data.label.is_empty()).then(|| Box::from(data.label.get()));
        let store = if let Some(map) = map {
            let range = |ptr: *const u8, len| {
                let start = ptr as usize - bytes.as_ptr() as usize;
                start..start + len
            };
            ChunkedPathStore::Mapped {
                map,
                chunks: range(data.chunks.as_ptr().cast(), size_of_val(data.chunks.get())),
                words: range(
                    data.indices.as_ptr().cast(),
                    size_of_val(data.indices.get()),
                ),
            }
        } else {
            ChunkedPathStore::from_parts(
                data.chunks.iter().map(|c| SimdChunk(c.0)).collect(),
                data.indices.iter().map(|i| i.to_native()).collect(),
            )
        };
        Ok((
            data,
            Self {
                label,
                layout,
                store: Arc::new(store),
                dirs: Vec::new(),
                files: Vec::new(),
            },
        ))
    }

    fn decode(bytes: &[u8], map: Option<Arc<memmap2::Mmap>>) -> Result<Self, Error> {
        let (data, snapshot) = Self::archive(bytes, map)?;
        let store = &snapshot.store;
        let indices = store.indices();
        let chunks = store.chunks();
        let arena = store.as_arena_ptr();
        let mut dirs: Vec<DirItem> = Vec::new();
        dirs.try_reserve_exact(data.dirs.len())
            .map_err(|_| Error::LayerFormat("directory table too large"))?;
        // Rotate the buffers so comparisons can reuse the preceding record's bytes.
        let (mut path_buf, mut previous_buf) =
            (&mut [0u8; PATH_BUF_SIZE], &mut [0u8; PATH_BUF_SIZE]);
        for dir in data.dirs.iter() {
            let last_segment = dir.last_segment.to_native();
            let (mut path, text) = read_chunked(dir, chunks, indices, path_buf)?;
            if !(text.is_empty() || text.strip_suffix('/').is_some_and(is_relative_file_path))
                || last_segment != last_segment_offset(text)
            {
                return Err(Error::LayerFormat("invalid directory path"));
            }
            if dirs
                .last()
                .is_some_and(|prev| &previous_buf[..prev.path.byte_len as usize] >= text.as_bytes())
            {
                return Err(Error::LayerFormat("directory table out of order"));
            }
            path.filename_offset = path.byte_len;
            dirs.push(DirItem::new(path, last_segment));
            std::mem::swap(&mut path_buf, &mut previous_buf);
        }

        let mut sorted = true;
        let mut files: Vec<FileItem> = Vec::new();
        files
            .try_reserve_exact(data.files.len())
            .map_err(|_| Error::LayerFormat("file table too large"))?;
        for record in data.files.iter() {
            let offset = record.path.last_segment.to_native();
            let parent_dir_index = record.parent.to_native();
            let parent = dirs
                .get(parent_dir_index as usize)
                .ok_or(Error::LayerFormat("parent dir out of range"))?;
            let (mut path, text) = read_chunked(&record.path, chunks, indices, path_buf)?;
            let (prefix, name) = text
                .split_at_checked(offset as usize)
                .ok_or(Error::LayerFormat("invalid filename offset"))?;
            if !is_file_name(name) || (offset == 0 && has_drive_prefix(name)) {
                return Err(Error::LayerFormat("invalid file path"));
            }
            let previous = files.last();
            let same_dir = previous.is_some_and(|prev| prev.parent_dir_index == parent_dir_index);
            // The preceding file already established this prefix for a run in
            // one directory. Read the directory record only when the run changes.
            let parent_path = if same_dir {
                &previous_buf[..parent.path.byte_len as usize]
            } else {
                parent.read_relative_path(arena, previous_buf).as_bytes()
            };
            if prefix.as_bytes() != parent_path {
                return Err(Error::LayerFormat("parent directory does not match path"));
            }

            path.filename_offset = offset;
            let file = restore_file(record, path, text);
            if let Some(prev) = previous {
                let order = prev.parent_dir_index.cmp(&parent_dir_index).then_with(|| {
                    previous_buf[offset as usize..prev.path.byte_len as usize].cmp(name.as_bytes())
                });
                if order.is_eq() {
                    return Err(Error::LayerFormat("duplicate file path"));
                }
                sorted &= order.is_lt();
                let valid = match snapshot.layout {
                    SnapshotLayout::Sorted => order.is_lt(),
                    SnapshotLayout::BasePartitioned => (!is_indexable(prev))
                        .cmp(&!is_indexable(&file))
                        .then(order)
                        .is_lt(),
                    SnapshotLayout::Unsorted => true,
                };
                if !valid {
                    return Err(Error::LayerFormat("file table out of order"));
                }
            }
            files.push(file);
            std::mem::swap(&mut path_buf, &mut previous_buf);
        }

        if !sorted {
            check_duplicate_paths(
                &files,
                store,
                snapshot.layout == SnapshotLayout::BasePartitioned,
            )?;
        }
        Ok(Self {
            files,
            dirs,
            ..snapshot
        })
    }
}

fn disk_path(record: &ArchivedDiskPath, filename: u16) -> ChunkedString {
    ChunkedString::new(record.index.to_native(), record.len.to_native(), filename)
}

fn restore_file(record: &ArchivedDiskFile, path: ChunkedString, name: &str) -> FileItem {
    let size = record.size.to_native();
    let mut file = FileItem::new_raw(
        path.filename_offset,
        size,
        record.modified.to_native(),
        None,
        record.binary,
    );
    file.set_size_needs_stat(size == 0);
    file.mark_definition_language(name);
    file.set_path(path);
    file.parent_dir_index = record.parent.to_native();
    file
}

// Only checked UTF-8 may enter the path store exposed to search. Normal path
// readers assume that invariant, so they cannot be used on unvalidated bytes.
fn read_chunked<'a>(
    record: &ArchivedDiskPath,
    chunks: &[SimdChunk],
    indices: &[u32],
    buf: &'a mut [u8; PATH_BUF_SIZE],
) -> Result<(ChunkedString, &'a str), Error> {
    let path = disk_path(record, 0);
    let text = path
        .checked_str(chunks, indices, &mut buf[..PATH_BUF_SIZE - 1])
        .ok_or(Error::LayerFormat("invalid path record or UTF-8"))?;
    Ok((path, text))
}

// A strictly sorted stream has already proved uniqueness during decoding.
fn check_duplicate_paths(
    files: &[FileItem],
    store: &ChunkedPathStore,
    partitioned: bool,
) -> Result<(), Error> {
    let arena = store.as_arena_ptr();
    let mut left = [0u8; PATH_BUF_SIZE];
    let mut right = [0u8; PATH_BUF_SIZE];
    let mut compare = |a: &FileItem, b: &FileItem| {
        a.parent_dir_index.cmp(&b.parent_dir_index).then_with(|| {
            a.path
                .read_to_buf(arena, &mut left)
                .cmp(b.path.read_to_buf(arena, &mut right))
        })
    };
    if partitioned {
        // Both runs are sorted. Check for duplicates across the boundary
        // without storing another copy of the file paths.
        let mid = files.partition_point(is_indexable);
        let (mut i, mut j) = (0, mid);
        while i < mid && j < files.len() {
            match compare(&files[i], &files[j]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => return Err(Error::LayerFormat("duplicate file path")),
            }
        }
    } else {
        let mut ordered: Vec<_> = files.iter().collect();
        ordered.sort_unstable_by(|a, b| compare(a, b));
        if ordered
            .windows(2)
            .any(|pair| compare(pair[0], pair[1]).is_eq())
        {
            return Err(Error::LayerFormat("duplicate file path"));
        }
    }
    Ok(())
}

// The scan and the decoder share these rules. `\` and drive prefixes
// only split paths on Windows, so elsewhere they are plain name bytes.
fn is_file_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let separator = if cfg!(windows) {
        memchr::memchr3(b'/', b'\\', 0, bytes)
    } else {
        memchr::memchr2(b'/', 0, bytes)
    };
    !matches!(name, "" | "." | "..") && separator.is_none()
}

fn has_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    cfg!(windows) && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_relative_file_path(path: &str) -> bool {
    !has_drive_prefix(path) && path.split('/').all(is_file_name)
}

pub(crate) fn last_segment_offset(dir: &str) -> u16 {
    let trimmed = dir.trim_end_matches('/');
    trimmed.rfind('/').map(|i| i + 1).unwrap_or(0) as u16
}

// `(dir, name)` ordering shared by the base scan, sealed layers and lookups.
#[inline]
pub(crate) fn dir_name_key(path: &str, filename_offset: u16) -> (&[u8], &[u8]) {
    let (dir, name) = path.as_bytes().split_at(filename_offset as usize);
    (dir, name)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn snapshot(paths: &[&str]) -> LayerSnapshot {
        let tmp = tempfile::tempdir().unwrap();
        for path in paths {
            let file = tmp.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "text").unwrap();
        }
        let mut picker = crate::file_picker::FilePicker::new(crate::FilePickerOptions {
            base_path: tmp.path().to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let mut snap = picker.export_layer(0).unwrap();
        snap.label = Some("test".into());
        snap
    }

    #[test]
    fn snapshot_round_trips_through_bytes() {
        let snap = snapshot(&["src/main.rs", "src/lib.rs", "assets/logo.png", "README.md"]);
        let mut bytes = Vec::new();
        let written = snap.write_to(&mut bytes).unwrap();
        assert_eq!(written as usize, bytes.len());

        let back = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(back.label(), Some("test"));
        assert_eq!(back.layout(), snap.layout());
        assert_eq!(
            back.relative_paths().collect::<Vec<_>>(),
            snap.relative_paths().collect::<Vec<_>>()
        );
        assert_eq!(
            back.dir_paths().collect::<Vec<_>>(),
            snap.dir_paths().collect::<Vec<_>>()
        );
        assert_eq!(back.arena_bytes(), snap.arena_bytes());

        for (a, b) in back.files.iter().zip(&snap.files) {
            assert_eq!(a.size, b.size);
            assert_eq!(a.modified, b.modified);
            assert_eq!(a.is_binary(), b.is_binary());
            assert_eq!(a.parent_dir_index, b.parent_dir_index);
        }
        assert!(
            back.files.iter().any(|f| f.is_binary()),
            "png is binary by extension"
        );
    }

    #[test]
    fn sparse_snapshot_keeps_shared_chunks_and_writes_only_live_paths() {
        let original = snapshot(&[
            "shared-prefix-01/alpha.rs",
            "shared-prefix-01/private-marker01.rs",
            "shared-prefix-01/δ.rs",
        ]);
        assert!(original.compact_paths_for_write().unwrap().is_none());
        let mut filtered = original.clone();
        filtered.files.remove(1);
        let mut bytes = Vec::new();
        let written = filtered.write_to(&mut bytes).unwrap();
        assert_eq!(written as usize, bytes.len());
        assert!(!bytes.windows(16).any(|w| w == b"private-marker01"));
        let decoded = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert!(decoded.relative_paths().eq(filtered.relative_paths()));
        assert!(decoded.dir_paths().eq(original.dir_paths()));
        assert!(decoded.compact_paths_for_write().unwrap().is_none());
        assert_eq!(original.file_count(), 3);
        assert!(Arc::ptr_eq(&original.store, &filtered.store));
        let mut again = Vec::new();
        decoded.write_to(&mut again).unwrap();
        assert_eq!(again, bytes);
    }

    #[test]
    fn corrupt_bytes_are_rejected_not_panicked() {
        let snap = snapshot(&["a/b.rs", "c.rs"]);
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();

        assert!(LayerSnapshot::from_bytes(&bytes[..bytes.len() - 3]).is_err());
        assert!(LayerSnapshot::from_bytes(b"nope").is_err());

        let data = archived(&bytes);
        for field in [
            offset(&bytes, &data.format),
            offset(&bytes, &data.files),
            offset(&bytes, &data.layout),
            offset(&bytes, &data.files[0].binary),
            offset(&bytes, &data.indices[0]),
            offset(&bytes, &data.files[0].path.index),
            offset(&bytes, &data.chunks[0]),
        ] {
            let mut bad = bytes.clone();
            bad[field..field + 4].fill(0xff);
            assert!(LayerSnapshot::from_bytes(&bad).is_err());
        }

        let mut unaligned = vec![0];
        unaligned.extend_from_slice(&bytes);
        assert!(LayerSnapshot::from_bytes(&unaligned[1..]).is_ok());
    }

    #[test]
    fn decoder_checks_directory_and_parent_paths_even_when_records_are_in_bounds() {
        let snap = snapshot(&["root", "ab/file"]);
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        let data = archived(&bytes);
        let parent = offset(&bytes, &data.files[1].parent);
        let mut bad = bytes.clone();
        bad[parent..parent + 4].fill(0);
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        let mut bad = bytes.clone();
        bad[offset(&bytes, &data.dirs[1].last_segment)] = 1;
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        let mut bad_prefixes = vec![b"../", b"/x/", b"x//"];
        if cfg!(windows) {
            bad_prefixes.extend([b"C:/", b"x\\/"]);
        }
        for bad_prefix in bad_prefixes {
            let mut bad = bytes.clone();
            for chunk in data.chunks.iter().filter(|c| c.0.starts_with(b"ab/")) {
                let start = offset(&bytes, chunk);
                bad[start..start + 3].copy_from_slice(bad_prefix);
            }
            assert!(LayerSnapshot::from_bytes(&bad).is_err(), "{bad_prefix:?}");
        }

        let mut unordered = snap;
        unordered.dirs.swap(0, 1);
        let mut bad = Vec::new();
        unordered.write_to(&mut bad).unwrap();
        assert!(matches!(
            LayerSnapshot::from_bytes(&bad),
            Err(Error::LayerFormat("directory table out of order"))
        ));

        let mut bad = bytes;
        bad.push(0);
        assert!(LayerSnapshot::from_bytes(&bad).is_err());
    }

    #[test]
    fn checked_load_rejects_incorrect_layout_claims() {
        // A changed size can move the first file out of the indexable partition.
        let mut snap = snapshot(&["a", "b", "c"]);
        snap.files[0].size = 0;
        snap.layout = SnapshotLayout::BasePartitioned;
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        assert!(matches!(
            LayerSnapshot::from_bytes(&bytes),
            Err(Error::LayerFormat("file table out of order"))
        ));

        snap.layout = SnapshotLayout::Sorted;
        snap.files.rotate_right(1);
        bytes.clear();
        snap.write_to(&mut bytes).unwrap();
        assert!(matches!(
            LayerSnapshot::from_bytes(&bytes),
            Err(Error::LayerFormat("file table out of order"))
        ));

        snap.layout = SnapshotLayout::Unsorted;
        bytes.clear();
        snap.write_to(&mut bytes).unwrap();
        assert_eq!(
            LayerSnapshot::from_bytes(&bytes).unwrap().layout(),
            SnapshotLayout::Unsorted
        );

        snap.files[2].path = snap.files[0].path.clone();
        bytes.clear();
        snap.write_to(&mut bytes).unwrap();
        assert!(LayerSnapshot::from_bytes(&bytes).is_err());
    }

    #[test]
    fn nonadjacent_duplicates_across_two_sorted_partitions_are_rejected() {
        let mut snap = snapshot(&["a", "b", "c"]);
        snap.files[0].size = 1;
        snap.files[2].size = 0;
        snap.files[2].path = snap.files[0].path.clone();
        snap.layout = SnapshotLayout::BasePartitioned;
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        assert!(LayerSnapshot::from_bytes(&bytes).is_err());
    }

    #[test]
    fn oversized_label_is_rejected_before_writing() {
        let mut snap = snapshot(&[]);
        snap.label = Some("a".repeat(u16::MAX as usize + 1).into());
        let mut bytes = Vec::new();
        assert!(snap.write_to(&mut bytes).is_err());
        assert!(bytes.is_empty());
    }

    #[test]
    fn filename_offset_inside_a_char_is_rejected() {
        let snap = snapshot(&["é/x.rs"]);
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();

        let offset_pos = offset(&bytes, &archived(&bytes).files[0].path.last_segment);
        bytes[offset_pos] = 1;
        assert!(LayerSnapshot::from_bytes(&bytes).is_err());
    }

    #[test]
    fn save_replaces_complete_snapshots_and_preserves_the_old_one_on_failure() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layer.fff");
        snapshot(&["old"]).save(&path).unwrap();
        let mut reader = std::fs::File::open(&path).unwrap();
        let mut invalid = snapshot(&[]);
        invalid.label = Some("a".repeat(u16::MAX as usize + 1).into());
        assert!(invalid.save(&path).is_err());
        assert_eq!(
            LayerSnapshot::load(&path)
                .unwrap()
                .relative_paths()
                .collect::<Vec<_>>(),
            ["old"]
        );

        snapshot(&["new"]).save(&path).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(
            LayerSnapshot::from_bytes(&bytes)
                .unwrap()
                .relative_paths()
                .collect::<Vec<_>>(),
            ["old"]
        );
        assert_eq!(
            LayerSnapshot::load(&path)
                .unwrap()
                .relative_paths()
                .collect::<Vec<_>>(),
            ["new"]
        );
    }

    #[test]
    fn save_respects_a_read_only_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layer.fff");
        snapshot(&["old"]).save(&path).unwrap();
        let original = path.metadata().unwrap().permissions();
        let mut read_only = original.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&path, read_only).unwrap();
        let result = snapshot(&["new"]).save(&path);
        std::fs::set_permissions(&path, original).unwrap();
        assert!(result.is_err());
        assert_eq!(
            LayerSnapshot::load(&path)
                .unwrap()
                .relative_paths()
                .collect::<Vec<_>>(),
            ["old"]
        );
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn trusted_mapping_restores_the_same_paths_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base.fff");
        let original = snapshot(&["é/a.rs", "src/long-name-across-chunks.ts", "image.png"]);
        original.save(&path).unwrap();
        // SAFETY: this test owns the file and maps the unmodified output of save.
        let (checked, trusted) = unsafe {
            (
                LayerSnapshot::map(&path).unwrap(),
                LayerSnapshot::map_unchecked(&path).unwrap(),
            )
        };
        assert!(matches!(&*trusted.store, ChunkedPathStore::Mapped { .. }));
        assert!(checked.dir_paths().eq(trusted.dir_paths()));
        assert!(checked.relative_paths().eq(trusted.relative_paths()));
        for (a, b) in checked.files.iter().zip(&trusted.files) {
            assert_eq!(a.supports_definitions(), b.supports_definitions());
            assert_eq!(a.size_needs_stat(), b.size_needs_stat());
        }
        let mut encoded = Vec::new();
        trusted.write_to(&mut encoded).unwrap();
        assert_eq!(encoded, std::fs::read(path).unwrap());
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn mapping_keeps_the_original_paths_after_atomic_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base.fff");
        let original = snapshot(&["é/a.rs", "é/long-directory-name/file.rs"]);
        original.save(&path).unwrap();
        // SAFETY: this test only publishes by atomic replacement while a reader is live.
        let mapped = unsafe { LayerSnapshot::map(&path) }.unwrap();
        let ChunkedPathStore::Mapped { map, .. } = mapped.store.as_ref() else {
            panic!("expected mapped storage")
        };
        let bytes = map.as_ptr_range();
        assert!(bytes.contains(&mapped.store.chunks().as_ptr().cast()));
        assert!(bytes.contains(&mapped.store.indices().as_ptr().cast()));
        let mut encoded = Vec::new();
        mapped.write_to(&mut encoded).unwrap();
        assert_eq!(encoded, std::fs::read(&path).unwrap());
        let retained = mapped.clone();
        drop(mapped);
        snapshot(&[]).save(&path).unwrap();
        assert!(retained.relative_paths().eq(original.relative_paths()));
        assert_eq!(
            unsafe { LayerSnapshot::map(&path) }.unwrap().file_count(),
            0
        );
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn mapped_loader_validates_chunk_references_before_search() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("broken.fff");
        let mut bytes = Vec::new();
        snapshot(&["é.rs"]).write_to(&mut bytes).unwrap();
        let words = offset(&bytes, &archived(&bytes).indices[0]);
        bytes[words..words + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&file, bytes).unwrap();
        // SAFETY: the test owns the file and leaves it unchanged.
        assert!(matches!(
            unsafe { LayerSnapshot::map(file) },
            Err(Error::LayerFormat("invalid path record or UTF-8"))
        ));
    }

    #[test]
    fn save_and_load_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layer.fff");
        let snap = snapshot(&["x/y/z.rs"]);
        let written = snap.save(&path).unwrap();
        assert_eq!(written, std::fs::metadata(&path).unwrap().len());

        let back = LayerSnapshot::load(&path).unwrap();
        assert_eq!(back.relative_paths().collect::<Vec<_>>(), ["x/y/z.rs"]);
        assert!(LayerSnapshot::load(dir.path().join("missing")).is_err());
    }

    fn archived(bytes: &[u8]) -> &ArchivedDiskSnapshot<'_> {
        rkyv::access::<ArchivedDiskSnapshot, ArchiveError>(bytes).unwrap()
    }

    fn offset<T>(bytes: &[u8], field: &T) -> usize {
        std::ptr::from_ref(field) as usize - bytes.as_ptr() as usize
    }
}
