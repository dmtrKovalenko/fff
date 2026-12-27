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
use crate::simd_path::{ChunkedPathStore, ChunkedPathStoreBuilder, ChunkedString, SimdChunk};
use crate::types::{DirItem, FileItem};

const LEGACY_FORMAT: [u8; 8] = *b"FFFRKYV4";
const FORMAT: [u8; 8] = *b"FFFRKYV5";

#[derive(Archive, Serialize)]
struct DiskSnapshot<'a> {
    format: [u8; 8],
    indexable_count: u32,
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
    language: u8,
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
    pub(crate) indexable_count: usize,
}

impl std::fmt::Debug for LayerSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayerSnapshot")
            .field("label", &self.label)
            .field("files", &self.files.len())
            .field("dirs", &self.dirs.len())
            .field("arena_bytes", &self.store.arena_bytes())
            .field("indexable_count", &self.indexable_count)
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

    pub fn indexable_count(&self) -> usize {
        self.indexable_count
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

    /// Maps trusted V5 paths directly. V4 paths are checked and converted in memory.
    /// # Safety
    /// Only map intact FFF snapshots from the same platform. Keep the file immutable
    /// until all readers close. Corrupt records or in-place writes can cause undefined behavior.
    pub unsafe fn map(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let io_err = |source| Error::LayerFile {
            path: path.to_owned(),
            source,
        };
        if cfg!(target_endian = "big")
            || std::any::TypeId::of::<rkyv::primitive::ArchivedU32>()
                != std::any::TypeId::of::<rkyv::rend::u32_le>()
        {
            return Err(io_err(io::Error::new(
                io::ErrorKind::Unsupported,
                "mapped layer indices require aligned little-endian words",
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
        let map = Arc::new(unsafe { memmap2::Mmap::map(&file) }.map_err(io_err)?);
        Self::decode(&map, Some(Arc::clone(&map)))
    }

    pub fn write_to<W: Write>(&self, w: W) -> io::Result<u64> {
        let label = self.label.as_deref().unwrap_or_default();
        if label.len() > u16::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot label too long",
            ));
        }
        let packed = self.compact_paths_for_write();
        let store = packed.as_ref().map_or(self.store.as_ref(), |(s, _)| s);
        // Relative pointers must reach the first chunk from the archive root.
        let max_bytes = store.arena_bytes() as u128
            + label.len() as u128
            + self.dirs.len() as u128 * size_of::<ArchivedDiskPath>() as u128
            + self.files.len() as u128 * size_of::<ArchivedDiskFile>() as u128
            + size_of::<ArchivedDiskSnapshot>() as u128
            + 32;
        if max_bytes > rkyv::primitive::FixedIsize::MAX as u128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot exceeds rkyv offset range",
            ));
        }
        let mut offsets = packed.as_ref().map(|(_, offsets)| offsets.iter().copied());
        let mut path = |p: &ChunkedString, last_segment| {
            let index = offsets
                .as_mut()
                .map_or_else(|| p.index_offset(), |it| it.next().unwrap());
            DiskPath {
                index,
                len: p.byte_len,
                last_segment,
            }
        };
        let snapshot = DiskSnapshot {
            format: FORMAT,
            indexable_count: self.indexable_count.try_into().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "too many indexable files")
            })?,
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
                    language: f.definition_language(),
                })
                .collect(),
        };
        let out = rkyv::api::high::to_bytes_in::<_, ArchiveError>(&snapshot, IoWriter::new(w))
            .map_err(io::Error::other)?;
        Ok(out.pos() as u64)
    }

    fn compact_paths_for_write(&self) -> Option<(ChunkedPathStore, Vec<u32>)> {
        let words = self.store.indices();
        let used = self
            .dirs
            .iter()
            .map(|d| &d.path)
            .chain(self.files.iter().map(|f| &f.path))
            .map(|p| p.stored_words(words) as u64)
            .sum::<u64>();
        if used == words.len() as u64 {
            return None;
        }
        let arena = self.store.as_arena_ptr();
        let mut builder = ChunkedPathStoreBuilder::with_capacity(self.files.len(), self.dirs.len());
        let mut offsets = Vec::with_capacity(self.dirs.len() + self.files.len());
        let mut path = String::new();
        for dir in &self.dirs {
            dir.path.write_to_string(arena, &mut path);
            offsets.push(builder.add_dir_immediate(&path).index_offset());
        }
        // Rebuild shared names too. The original occurrence may have been deleted.
        for file in &self.files {
            let parent = offsets[file.parent_dir_index as usize];
            offsets.push(builder.add_file_name(parent, file.path.filename_str(arena)));
        }
        Some((builder.finish(), offsets))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.as_ptr().align_offset(16) == 0 {
            return Self::decode(bytes, None);
        }
        let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(bytes.len());
        aligned.extend_from_slice(bytes);
        Self::decode(&aligned, None)
    }

    fn decode(bytes: &[u8], map: Option<Arc<memmap2::Mmap>>) -> Result<Self, Error> {
        let data = rkyv::access::<ArchivedDiskSnapshot, ArchiveError>(bytes)
            .map_err(|_| Error::LayerFormat("invalid or obsolete snapshot, rebuild the index"))?;
        let legacy = data.format == LEGACY_FORMAT;
        if (!legacy && data.format != FORMAT) || data.label.len() > u16::MAX as usize {
            return Err(Error::LayerFormat("invalid snapshot header"));
        }
        let indexable_count = data.indexable_count.to_native() as usize;
        if indexable_count > data.files.len() {
            return Err(Error::LayerFormat("invalid partition boundary"));
        }
        let label = (!data.label.is_empty()).then(|| Box::from(data.label.get()));
        let mut store = if let Some(map) = map {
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
        // Only unsafe map accepts trusted paths. Safe byte loads must check each descriptor.
        let trusted = !legacy && matches!(store, ChunkedPathStore::Mapped { .. });
        let mut upgrade = legacy
            .then(|| ChunkedPathStoreBuilder::with_capacity(data.files.len(), data.dirs.len()));
        let (mut buf, mut previous_buf) = (&mut [0; PATH_BUF_SIZE], &mut [0; PATH_BUF_SIZE]);
        let mut dirs: Vec<DirItem> = Vec::new();
        dirs.try_reserve_exact(data.dirs.len())
            .map_err(|_| Error::LayerFormat("directory table too large"))?;
        for dir in data.dirs.iter() {
            let last = dir.last_segment.to_native();
            let mut path = disk_path(dir, dir.len.to_native());
            if !trusted {
                let text = checked_path(&path, &store, buf)?;
                if !(text.is_empty() || text.strip_suffix('/').is_some_and(is_relative_file_path))
                    || last != last_segment_offset(text)
                {
                    return Err(Error::LayerFormat("invalid directory path"));
                }
                if dirs.last().is_some_and(|prev| {
                    &previous_buf[..prev.path.byte_len as usize] >= text.as_bytes()
                }) {
                    return Err(Error::LayerFormat("directory table out of order"));
                }
                if let Some(builder) = &mut upgrade {
                    path = builder.add_dir_immediate(text);
                }
                std::mem::swap(&mut buf, &mut previous_buf);
            }
            dirs.push(DirItem::new(path, last));
        }

        let mut files: Vec<FileItem> = Vec::new();
        files
            .try_reserve_exact(data.files.len())
            .map_err(|_| Error::LayerFormat("file table too large"))?;
        let mut sorted = true;
        let words = store.indices();
        let arena = store.as_arena_ptr();
        for record in data.files.iter() {
            let offset = record.path.last_segment.to_native();
            let mut path = disk_path(&record.path, offset);
            let parent = record.parent.to_native();
            let size = record.size.to_native();
            let mut file = FileItem::new_raw(
                offset,
                size,
                record.modified.to_native(),
                None,
                record.binary,
            );
            file.set_size_needs_stat(size == 0);
            file.parent_dir_index = parent;
            file.set_definition_language(record.language);
            if !trusted {
                let dir = &dirs
                    .get(parent as usize)
                    .ok_or(Error::LayerFormat("invalid parent directory"))?
                    .path;
                let (name, arena) = if let Some(builder) = &mut upgrade {
                    // V4 stores full file paths as chunk runs, like directories.
                    path.filename_offset = path.byte_len;
                    let text = checked_path(&path, &store, buf)?;
                    let (prefix, name) = text
                        .split_at_checked(offset as usize)
                        .ok_or(Error::LayerFormat("invalid filename offset"))?;
                    if !dir.equals(builder.as_arena_ptr(), prefix) {
                        return Err(Error::LayerFormat("parent directory does not match path"));
                    }
                    path = builder.add_file_with_parent(text, dir);
                    (name, builder.as_arena_ptr())
                } else {
                    if usize::from(path.byte_len) >= PATH_BUF_SIZE {
                        return Err(Error::LayerFormat("file path too long"));
                    }
                    // The directory has already been validated. Check its offset and the name.
                    let name = path
                        .checked_filename(words, dir)
                        .ok_or(Error::LayerFormat("invalid file record or UTF-8"))?;
                    (name, arena)
                };
                if !is_file_name(name) || (offset == 0 && has_drive_prefix(name)) {
                    return Err(Error::LayerFormat("invalid file path"));
                }
                if is_indexable(&file) != (files.len() < indexable_count) {
                    return Err(Error::LayerFormat("invalid partition boundary"));
                }
                if let Some(prev) = files.last() {
                    let order = prev
                        .parent_dir_index
                        .cmp(&parent)
                        .then_with(|| prev.path.filename_str(arena).cmp(name));
                    if files.len() == indexable_count {
                        sorted = order.is_lt();
                    } else if !order.is_lt() {
                        return Err(Error::LayerFormat("file table out of order"));
                    }
                }
            }
            file.set_path(path);
            files.push(file);
        }
        if let Some(builder) = upgrade {
            store = builder.finish();
        }
        if !sorted {
            check_duplicate_paths(&files, &store, indexable_count)?;
        }
        Ok(Self {
            label,
            indexable_count,
            store: Arc::new(store),
            files,
            dirs,
        })
    }
}

fn disk_path(record: &ArchivedDiskPath, filename: u16) -> ChunkedString {
    ChunkedString::new(record.index.to_native(), record.len.to_native(), filename)
}

fn checked_path<'a>(
    path: &ChunkedString,
    store: &ChunkedPathStore,
    buf: &'a mut [u8; PATH_BUF_SIZE],
) -> Result<&'a str, Error> {
    path.checked_str(
        store.chunks(),
        store.indices(),
        &mut buf[..PATH_BUF_SIZE - 1],
    )
    .ok_or(Error::LayerFormat("invalid path record or UTF-8"))
}

// A strictly sorted stream has already proved uniqueness during decoding.
fn check_duplicate_paths(
    files: &[FileItem],
    store: &ChunkedPathStore,
    mid: usize,
) -> Result<(), Error> {
    let arena = store.as_arena_ptr();
    let compare = |a: &FileItem, b: &FileItem| {
        a.parent_dir_index
            .cmp(&b.parent_dir_index)
            .then_with(|| a.path.filename_str(arena).cmp(b.path.filename_str(arena)))
    };
    let (mut i, mut j) = (0, mid);
    while i < mid && j < files.len() {
        match compare(&files[i], &files[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => return Err(Error::LayerFormat("duplicate file path")),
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
        assert_eq!(back.indexable_count(), snap.indexable_count());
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
            assert_eq!(a.definition_language(), b.definition_language());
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
        assert!(original.compact_paths_for_write().is_none());
        let mut filtered = original.clone();
        filtered.files.remove(1);
        filtered.indexable_count -= 1;
        let mut bytes = Vec::new();
        let written = filtered.write_to(&mut bytes).unwrap();
        assert_eq!(written as usize, bytes.len());
        assert!(!bytes.windows(16).any(|w| w == b"private-marker01"));
        let decoded = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert!(decoded.relative_paths().eq(filtered.relative_paths()));
        assert!(decoded.dir_paths().eq(original.dir_paths()));
        assert!(decoded.compact_paths_for_write().is_none());
        assert_eq!(original.file_count(), 3);
        assert!(Arc::ptr_eq(&original.store, &filtered.store));
        let mut again = Vec::new();
        decoded.write_to(&mut again).unwrap();
        assert_eq!(again, bytes);
    }

    #[test]
    fn shared_names_survive_removing_the_original() {
        let mut snap = snapshot(&["a/日本語-long-name.rs", "b/日本語-long-name.rs"]);
        let arena = snap.store.as_arena_ptr();
        let first = snap.files[0].path.filename_str(arena);
        let second = snap.files[1].path.filename_str(arena);
        assert_eq!(first.as_ptr(), second.as_ptr());
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        let data = archived(&bytes);
        let record = data.files[1].path.index.to_native() as usize;
        for word in [record, record + 1] {
            let mut bad = bytes.clone();
            let start = offset(&bytes, &data.indices[word]);
            bad[start..start + 4].fill(0xff);
            assert!(LayerSnapshot::from_bytes(&bad).is_err());
        }
        snap.files.remove(0);
        snap.indexable_count -= 1;
        bytes.clear();
        snap.write_to(&mut bytes).unwrap();
        let loaded = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert!(loaded.relative_paths().eq(["b/日本語-long-name.rs"]));
    }

    #[test]
    fn legacy_chunked_files_upgrade_on_load() {
        let mut chunks = [SimdChunk::default(); 2];
        chunks[0].0[..4].copy_from_slice(b"src/");
        chunks[1].0[..11].copy_from_slice(b"src/main.rs");
        let snapshot = DiskSnapshot {
            format: LEGACY_FORMAT,
            indexable_count: 1,
            label: "old",
            chunks: &chunks,
            indices: &[0, 1],
            dirs: vec![DiskPath {
                index: 0,
                len: 4,
                last_segment: 0,
            }],
            files: vec![DiskFile {
                size: 7,
                modified: 9,
                parent: 0,
                path: DiskPath {
                    index: 1,
                    len: 11,
                    last_segment: 4,
                },
                binary: false,
                language: 0,
            }],
        };
        let bytes = rkyv::to_bytes::<ArchiveError>(&snapshot).unwrap();
        let loaded = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.label(), Some("old"));
        assert!(loaded.relative_paths().eq(["src/main.rs"]));
        assert_eq!(
            loaded.files[0].file_name(loaded.store.as_arena_ptr()),
            "main.rs"
        );
        let mut upgraded = Vec::new();
        loaded.write_to(&mut upgraded).unwrap();
        assert_eq!(archived(&upgraded).format, FORMAT);
        assert!(
            LayerSnapshot::from_bytes(&upgraded)
                .unwrap()
                .relative_paths()
                .eq(loaded.relative_paths())
        );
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
            offset(&bytes, &data.indexable_count),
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
    fn checked_load_rejects_wrong_partition_and_unsorted_files() {
        let mut snap = snapshot(&["a", "b", "c"]);
        snap.indexable_count = 2;
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        assert!(matches!(
            LayerSnapshot::from_bytes(&bytes),
            Err(Error::LayerFormat("invalid partition boundary"))
        ));

        snap.indexable_count = 3;
        snap.files.rotate_right(1);
        bytes.clear();
        snap.write_to(&mut bytes).unwrap();
        assert!(matches!(
            LayerSnapshot::from_bytes(&bytes),
            Err(Error::LayerFormat("file table out of order"))
        ));
    }

    #[test]
    fn nonadjacent_duplicates_across_two_sorted_partitions_are_rejected() {
        let mut snap = snapshot(&["a", "b", "c"]);
        snap.files[0].size = 1;
        snap.files[2].size = 0;
        snap.files[2].path = snap.files[0].path.clone();
        snap.indexable_count = 2;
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
        let checked = LayerSnapshot::load(&path).unwrap();
        // SAFETY: this test owns the file and maps the unmodified output of save.
        let trusted = unsafe { LayerSnapshot::map(&path) }.unwrap();
        assert!(matches!(&*trusted.store, ChunkedPathStore::Mapped { .. }));
        assert!(checked.dir_paths().eq(trusted.dir_paths()));
        assert!(checked.relative_paths().eq(trusted.relative_paths()));
        for (a, b) in original.files.iter().zip(&trusted.files) {
            assert_eq!(a.definition_language(), b.definition_language());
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
