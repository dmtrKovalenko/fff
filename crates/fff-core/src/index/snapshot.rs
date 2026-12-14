use std::borrow::Cow;
use std::io::{self, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use rayon::prelude::*;

use crate::constants::PATH_BUF_SIZE;
use crate::error::Error;
use crate::file_picker::is_indexable;
use crate::parallelism::BACKGROUND_THREAD_POOL;
use crate::simd_path::{
    ChunkedPathStore, ChunkedPathStoreBuilder, ChunkedString, SIMD_CHUNK_BYTES, SimdChunk,
};
use crate::types::{DirItem, FileItem};

const MAGIC: &[u8; 8] = b"FFFLAYER";
const FORMAT_VERSION: u32 = 1;
const HEADER_BYTES: usize = 32;
const MIN_DIR_RECORD: usize = 8;
const MIN_FILE_RECORD: usize = 29;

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

/// One file handed to [`LayerBuilder`] or `FilePicker::add_entries`. Paths are
/// relative to the picker base and use `/` separators.
#[derive(Clone, Debug)]
pub struct IndexEntry<'a> {
    pub relative_path: &'a str,
    /// Size in bytes. A zero size is resolved from the file during grep.
    pub size: u64,
    /// Unix seconds. `0` when unknown.
    pub modified: u64,
    /// `None` classifies by extension.
    pub binary: Option<bool>,
}

impl<'a> IndexEntry<'a> {
    pub fn new(relative_path: &'a str) -> Self {
        Self {
            relative_path,
            size: 0,
            modified: 0,
            binary: None,
        }
    }

    pub fn with_metadata(mut self, size: u64, modified: u64) -> Self {
        self.size = size;
        self.modified = modified;
        self
    }

    pub fn with_binary(mut self, binary: bool) -> Self {
        self.binary = Some(binary);
        self
    }

    pub(crate) fn is_binary(&self) -> bool {
        self.binary.unwrap_or_else(|| {
            let name = &self.relative_path[filename_offset(self.relative_path)..];
            crate::file_picker::is_known_binary_extension_basename(name)
        })
    }
}

struct PendingEntry {
    path: String,
    filename_offset: u16,
    size: u64,
    modified: u64,
    binary: bool,
}

/// Accumulates files off-lock, then freezes them into a [`LayerSnapshot`] whose
/// paths live in one deduplicated arena. Nothing touches the filesystem.
pub struct LayerBuilder {
    label: Option<Box<str>>,
    entries: Vec<PendingEntry>,
}

impl LayerBuilder {
    pub fn new(label: Option<&str>) -> Self {
        Self {
            label: label.map(Box::from),
            entries: Vec::new(),
        }
    }

    pub fn with_capacity(label: Option<&str>, files: usize) -> Self {
        Self {
            label: label.map(Box::from),
            entries: Vec::with_capacity(files),
        }
    }

    /// Returns `false` for paths that cannot be stored as portable, root-relative file names.
    pub fn push(&mut self, entry: &IndexEntry<'_>) -> bool {
        let Some(path) = normalize_relative_path(entry.relative_path) else {
            return false;
        };

        self.entries.push(PendingEntry {
            filename_offset: filename_offset(&path) as u16,
            binary: entry.is_binary(),
            size: entry.size,
            modified: entry.modified,
            path: path.into_owned(),
        });
        true
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Sorts by `(dir, name)`, keeps the first entry for each path, derives every ancestor
    /// dir and packs paths into a fresh arena.
    pub fn finish(self) -> LayerSnapshot {
        let mut entries = self.entries;
        BACKGROUND_THREAD_POOL.install(|| {
            entries.par_sort_by(|a, b| {
                dir_name_key(&a.path, a.filename_offset)
                    .cmp(&dir_name_key(&b.path, b.filename_offset))
            });
        });
        entries.dedup_by(|a, b| a.path == b.path);

        let mut dir_paths: Vec<&str> = Vec::with_capacity(entries.len() / 8 + 1);
        let mut prev_dir = "\0";
        for entry in &entries {
            let dir = &entry.path[..entry.filename_offset as usize];
            if dir == prev_dir {
                continue;
            }
            prev_dir = dir;
            // Entries are dir-sorted so the ancestors of `dir` either were
            // pushed already or are pushed now, ahead of the sort below.
            let mut end = dir.len();
            while end > 0 {
                dir_paths.push(&dir[..end]);
                end = dir[..end - 1].rfind('/').map(|i| i + 1).unwrap_or(0);
            }
            dir_paths.push("");
        }
        dir_paths.sort_unstable();
        dir_paths.dedup();

        let mut store = ChunkedPathStoreBuilder::new(entries.len() + dir_paths.len());
        let dirs: Vec<DirItem> = dir_paths
            .iter()
            .map(|dir| DirItem::new(store.add_dir_immediate(dir), last_segment_offset(dir)))
            .collect();

        let mut files = Vec::with_capacity(entries.len());
        let mut prev_dir = "\0";
        let mut dir_idx = 0u32;
        for entry in &entries {
            let dir = &entry.path[..entry.filename_offset as usize];
            if dir != prev_dir {
                dir_idx = dir_paths
                    .binary_search(&dir)
                    .expect("ancestor dirs cover every file") as u32;
                prev_dir = dir;
            }

            let mut file = FileItem::new_raw(
                entry.filename_offset,
                entry.size,
                entry.modified,
                None,
                entry.binary,
            );
            file.set_size_needs_stat(entry.size == 0);
            file.mark_definition_language(&entry.path);
            file.set_path(store.add_file_immediate(&entry.path, entry.filename_offset));
            file.parent_dir_index = dir_idx;
            files.push(file);
        }

        LayerSnapshot {
            label: self.label,
            store: Arc::new(store.finish()),
            files,
            dirs,
            layout: SnapshotLayout::Sorted,
        }
    }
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
        let path = path.as_ref();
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
        let map = Arc::new(unsafe { memmap2::Mmap::map(&file) }.map_err(io_err)?);
        Self::decode(&map, |chunks, words| ChunkedPathStore::Mapped {
            map: Arc::clone(&map),
            chunks,
            words,
        })
    }

    // Little-endian: 32 B header, label padded to 16 B, raw chunk arena, raw
    // chunk index table, then dir and file records (see `write_chunked`).
    pub fn write_to<W: Write>(&self, mut w: W) -> io::Result<u64> {
        let label = self.label.as_deref().unwrap_or("").as_bytes();
        let packed = self.compact_paths_for_write()?;
        let store = packed.as_ref().unwrap_or(&self.store);
        let mut next_offset = packed.as_ref().map(|_| 0u32);
        let chunks = store.chunks();
        let indices = store.indices();

        let overflow = |_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot exceeds format limits",
            )
        };
        let mut header = [0u8; HEADER_BYTES];
        header[..8].copy_from_slice(MAGIC);
        header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        header[12] = self.layout as u8;
        header[14..16]
            .copy_from_slice(&u16::try_from(label.len()).map_err(overflow)?.to_le_bytes());
        header[16..20].copy_from_slice(
            &u32::try_from(self.files.len())
                .map_err(overflow)?
                .to_le_bytes(),
        );
        header[20..24].copy_from_slice(
            &u32::try_from(self.dirs.len())
                .map_err(overflow)?
                .to_le_bytes(),
        );
        header[24..28]
            .copy_from_slice(&u32::try_from(chunks.len()).map_err(overflow)?.to_le_bytes());
        header[28..32].copy_from_slice(
            &u32::try_from(indices.len())
                .map_err(overflow)?
                .to_le_bytes(),
        );
        w.write_all(&header)?;
        w.write_all(label)?;

        let pad = label.len().next_multiple_of(SIMD_CHUNK_BYTES) - label.len();
        w.write_all(&[0u8; SIMD_CHUNK_BYTES][..pad])?;
        let mut written = (HEADER_BYTES + label.len() + pad) as u64;

        // SAFETY: SimdChunk is repr(C, align(16)) over [u8; 16] with no padding.
        let arena_bytes = unsafe {
            std::slice::from_raw_parts(
                chunks.as_ptr() as *const u8,
                chunks.len() * SIMD_CHUNK_BYTES,
            )
        };
        w.write_all(arena_bytes)?;
        written += arena_bytes.len() as u64;

        // Encode the table in batches to keep write_to efficient for unbuffered writers.
        let mut words = [[0u8; 4]; 1024];
        for batch in indices.chunks(words.len()) {
            for (slot, index) in words.iter_mut().zip(batch) {
                *slot = index.to_le_bytes();
            }
            let bytes = words[..batch.len()].as_flattened();
            w.write_all(bytes)?;
            written += bytes.len() as u64;
        }

        let mut buf = Vec::with_capacity(64);
        for dir in &self.dirs {
            buf.clear();
            buf.extend_from_slice(&dir.last_segment_offset().to_le_bytes());
            write_chunked(&mut buf, &dir.path, &mut next_offset);
            w.write_all(&buf)?;
            written += buf.len() as u64;
        }

        for file in &self.files {
            buf.clear();
            buf.extend_from_slice(&file.size.to_le_bytes());
            buf.extend_from_slice(&file.modified.to_le_bytes());
            buf.push(file.is_binary() as u8);
            buf.extend_from_slice(&file.path.filename_offset.to_le_bytes());
            buf.extend_from_slice(&file.parent_dir_index.to_le_bytes());
            write_chunked(&mut buf, &file.path, &mut next_offset);
            w.write_all(&buf)?;
            written += buf.len() as u64;
        }

        Ok(written)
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
        Self::decode(bytes, |chunks, words| {
            let (chunks, _) = bytes[chunks].as_chunks::<SIMD_CHUNK_BYTES>();
            let (words, _) = bytes[words].as_chunks::<4>();
            ChunkedPathStore::from_parts(
                chunks.iter().copied().map(SimdChunk).collect(),
                words.iter().copied().map(u32::from_le_bytes).collect(),
            )
        })
    }

    fn decode(
        bytes: &[u8],
        make_store: impl FnOnce(Range<usize>, Range<usize>) -> ChunkedPathStore,
    ) -> Result<Self, Error> {
        let mut cur = Cursor { bytes, pos: 0 };
        if cur.take(8)? != MAGIC {
            return Err(Error::LayerFormat("bad magic"));
        }

        let version = cur.u32()?;
        if version != FORMAT_VERSION {
            return Err(Error::LayerFormat("unsupported version"));
        }

        let layout = match cur.u8()? {
            0 => SnapshotLayout::BasePartitioned,
            1 => SnapshotLayout::Sorted,
            2 => SnapshotLayout::Unsorted,
            _ => return Err(Error::LayerFormat("bad layout")),
        };
        if cur.u8()? != 0 {
            return Err(Error::LayerFormat("unsupported header flags"));
        }
        let label_len = cur.u16()? as usize;
        let file_count = cur.u32()? as usize;
        let dir_count = cur.u32()? as usize;
        let chunk_count = cur.u32()? as usize;
        let index_count = cur.u32()? as usize;

        let label = std::str::from_utf8(cur.take(label_len)?)
            .map_err(|_| Error::LayerFormat("label is not utf-8"))?;
        let label = (!label.is_empty()).then(|| Box::from(label));
        cur.take(label_len.next_multiple_of(SIMD_CHUNK_BYTES) - label_len)?;

        let byte_count = |count: usize, width: usize| {
            count
                .checked_mul(width)
                .ok_or(Error::LayerFormat("section too large"))
        };
        let chunks = cur.pos;
        cur.take(byte_count(chunk_count, SIMD_CHUNK_BYTES)?)?;
        let words = cur.pos;
        cur.take(byte_count(index_count, 4)?)?;
        if cur
            .remaining()
            .checked_sub(byte_count(dir_count, MIN_DIR_RECORD)?)
            != Some(byte_count(file_count, MIN_FILE_RECORD)?)
        {
            return Err(Error::LayerFormat("inconsistent record counts"));
        }
        let store = make_store(chunks..words, words..cur.pos);
        let indices = store.indices();
        let chunks = store.chunks();
        let arena = store.as_arena_ptr();
        if indices.iter().any(|&idx| idx as usize >= chunk_count) {
            return Err(Error::LayerFormat("chunk index out of range"));
        }

        let mut dirs: Vec<DirItem> = Vec::new();
        dirs.try_reserve_exact(dir_count)
            .map_err(|_| Error::LayerFormat("directory table too large"))?;
        // Rotate the buffers so comparisons can reuse the preceding record's bytes.
        let (mut path_buf, mut previous_buf) =
            (&mut [0u8; PATH_BUF_SIZE], &mut [0u8; PATH_BUF_SIZE]);
        for _ in 0..dir_count {
            let last_segment = cur.u16()?;
            let (mut path, text) = read_chunked(&mut cur, chunks, indices, path_buf)?;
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
        let mut partitioned = true;
        let mut files: Vec<FileItem> = Vec::new();
        files
            .try_reserve_exact(file_count)
            .map_err(|_| Error::LayerFormat("file table too large"))?;
        for _ in 0..file_count {
            let size = cur.u64()?;
            let modified = cur.u64()?;
            let binary = match cur.u8()? {
                0 => false,
                1 => true,
                _ => return Err(Error::LayerFormat("invalid binary flag")),
            };
            let offset = cur.u16()?;
            let parent_dir_index = cur.u32()?;
            let parent = dirs
                .get(parent_dir_index as usize)
                .ok_or(Error::LayerFormat("parent dir out of range"))?;
            let (mut path, text) = read_chunked(&mut cur, chunks, indices, path_buf)?;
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
            let mut file = FileItem::new_raw(offset, size, modified, None, binary);
            file.set_size_needs_stat(size == 0);
            file.mark_definition_language(text);
            file.set_path(path);
            file.parent_dir_index = parent_dir_index;
            if let Some(prev) = previous {
                let order = prev.parent_dir_index.cmp(&parent_dir_index).then_with(|| {
                    previous_buf[offset as usize..prev.path.byte_len as usize].cmp(name.as_bytes())
                });
                if order.is_eq() {
                    return Err(Error::LayerFormat("duplicate file path"));
                }
                sorted &= order.is_lt();
                partitioned &= (!is_indexable(prev))
                    .cmp(&!is_indexable(&file))
                    .then(order)
                    .is_lt();
            }
            files.push(file);
            std::mem::swap(&mut path_buf, &mut previous_buf);
        }

        // A watcher may have changed a file's size or binary flag since the
        // original scan. Never use a binary-search layout if its order changed.
        if !sorted {
            check_duplicate_paths(&files, &store, partitioned)?;
        }
        let layout = match layout {
            SnapshotLayout::BasePartitioned if !partitioned => SnapshotLayout::Unsorted,
            SnapshotLayout::Sorted if !sorted => SnapshotLayout::Unsorted,
            other => other,
        };
        Ok(Self {
            label,
            store: Arc::new(store),
            files,
            dirs,
            layout,
        })
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or(Error::LayerFormat("truncated"))?;
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }
}

// Path record: index_offset u32 into the store's chunk index table, byte_len u16.
fn write_chunked(buf: &mut Vec<u8>, path: &ChunkedString, next: &mut Option<u32>) {
    let offset = if let Some(pos) = next {
        let start = *pos;
        *pos += path.chunk_count() as u32;
        start
    } else {
        path.index_offset()
    };
    buf.extend_from_slice(&offset.to_le_bytes());
    buf.extend_from_slice(&path.byte_len.to_le_bytes());
}

// Only checked UTF-8 may enter the path store exposed to search. Normal path
// readers assume that invariant, so they cannot be used on unvalidated bytes.
fn read_chunked<'a>(
    cur: &mut Cursor<'_>,
    chunks: &[SimdChunk],
    indices: &[u32],
    buf: &'a mut [u8; PATH_BUF_SIZE],
) -> Result<(ChunkedString, &'a str), Error> {
    let index_offset = cur.u32()?;
    let byte_len = cur.u16()?;
    let path = ChunkedString::new(index_offset, byte_len, 0);
    let start = index_offset as usize;
    let len = byte_len as usize;
    let indices = start
        .checked_add(path.chunk_count())
        .and_then(|end| indices.get(start..end))
        .filter(|_| len < PATH_BUF_SIZE)
        .ok_or(Error::LayerFormat("inconsistent path record"))?;
    for (out, &index) in buf[..len].chunks_mut(SIMD_CHUNK_BYTES).zip(indices) {
        out.copy_from_slice(&chunks[index as usize].0[..out.len()]);
    }
    let text =
        std::str::from_utf8(&buf[..len]).map_err(|_| Error::LayerFormat("path is not utf-8"))?;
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

// The scan, `push` and the decoder share these rules. `\` and drive prefixes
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

pub(crate) fn normalize_relative_path(raw: &str) -> Option<Cow<'_, str>> {
    let raw = raw.trim_start_matches("./");
    let path = crate::path_utils::to_canonical_slashes(raw);
    let relative = path.trim_start_matches("./");
    if relative.len() >= PATH_BUF_SIZE || !is_relative_file_path(relative) {
        return None;
    }
    if path.len() == relative.len() {
        Some(path)
    } else {
        Some(Cow::Owned(relative.to_owned()))
    }
}

#[inline]
pub(crate) fn filename_offset(path: &str) -> usize {
    path.rfind('/').map(|i| i + 1).unwrap_or(0)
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
mod tests {
    use super::*;

    fn snapshot(paths: &[&str]) -> LayerSnapshot {
        let mut builder = LayerBuilder::new(Some("test"));
        for (i, p) in paths.iter().enumerate() {
            assert!(
                builder.push(
                    &IndexEntry::new(p).with_metadata(i as u64 * 10, 1_700_000_000 + i as u64)
                )
            );
        }
        builder.finish()
    }

    #[test]
    fn builder_sorts_dedups_and_derives_ancestor_dirs() {
        let snap = snapshot(&[
            "src/b/y.rs",
            "src/a.rs",
            "root.txt",
            "src/b/y.rs",
            "src/b/c/z.rs",
        ]);
        let paths: Vec<String> = snap.relative_paths().collect();
        assert_eq!(
            paths,
            ["root.txt", "src/a.rs", "src/b/y.rs", "src/b/c/z.rs"]
        );

        let dirs: Vec<String> = snap.dir_paths().collect();
        assert_eq!(dirs, ["", "src/", "src/b/", "src/b/c/"]);
        assert_eq!(snap.files[2].size, 0, "first duplicate supplies metadata");

        let arena = snap.store.as_arena_ptr();
        for file in &snap.files {
            let dir = snap.dirs[file.parent_dir_index as usize].relative_path(arena);
            assert_eq!(file.dir_str(arena), dir);
        }
    }

    #[test]
    fn builder_rejects_absolute_and_empty_paths() {
        let mut builder = LayerBuilder::new(None);
        for invalid in [
            "",
            "/etc/passwd",
            "dir/",
            "..",
            "../file",
            "dir/../file",
            "dir/./file",
            "dir//file",
            "file\0name",
        ] {
            assert!(!builder.push(&IndexEntry::new(invalid)), "{invalid:?}");
        }
        // Separators only on Windows; legal file names elsewhere.
        for windows_only in [
            "C:/file",
            "d:file",
            r"..\file",
            r"\file",
            r"\\host\share\file",
        ] {
            assert_eq!(
                builder.push(&IndexEntry::new(windows_only)),
                !cfg!(windows),
                "{windows_only:?}"
            );
        }
        assert!(builder.push(&IndexEntry::new("./ok.rs")));
        assert_eq!(builder.len(), if cfg!(windows) { 1 } else { 6 });
    }

    #[test]
    fn every_name_the_builder_accepts_decodes_on_the_same_platform() {
        let mut builder = LayerBuilder::new(None);
        for path in [r"a\b.rs", "c:x.rs", "d:/e.rs", "ok.rs"] {
            builder.push(&IndexEntry::new(path));
        }
        let snap = builder.finish();
        // Windows reads `a\b.rs` as `a/b.rs` and rejects the drive prefixes.
        assert_eq!(snap.file_count(), if cfg!(windows) { 2 } else { 4 });
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        assert_eq!(
            LayerSnapshot::from_bytes(&bytes).unwrap().file_count(),
            snap.file_count()
        );
    }

    #[test]
    fn snapshot_round_trips_through_bytes() {
        let snap = snapshot(&["src/main.rs", "src/lib.rs", "assets/logo.png", "README.md"]);
        let mut bytes = Vec::new();
        let written = snap.write_to(&mut bytes).unwrap();
        assert_eq!(written as usize, bytes.len());

        let back = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(back.label(), Some("test"));
        assert_eq!(back.layout(), SnapshotLayout::Sorted);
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

        let mut bad = bytes.clone();
        bad[8] = 99;
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        // Point the first chunk index past the arena.
        let arena_start = HEADER_BYTES + "test".len().next_multiple_of(SIMD_CHUNK_BYTES);
        let indices_start = arena_start + snap.store.chunks().len() * SIMD_CHUNK_BYTES;
        let mut bad = bytes.clone();
        bad[indices_start..indices_start + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        // Point a path's index run past the index table.
        let mut bad = bytes.clone();
        let offset_pos = bytes.len() - 6;
        bad[offset_pos..offset_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        // Huge counts in the header must not allocate before failing.
        let mut bad = bytes.clone();
        bad[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(LayerSnapshot::from_bytes(&bad).is_err());
        let mut bad = bytes.clone();
        bad[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        // Arena bytes that are not UTF-8.
        let mut bad = bytes.clone();
        bad[arena_start] = 0xff;
        assert!(LayerSnapshot::from_bytes(&bad).is_err());
    }

    #[test]
    fn decoder_checks_directory_and_parent_paths_even_when_records_are_in_bounds() {
        let snap = snapshot(&["root", "ab/file"]);
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        let files_start = bytes.len() - 2 * MIN_FILE_RECORD;
        let dirs_start = files_start - 2 * MIN_DIR_RECORD;

        let mut bad = bytes.clone();
        bad[files_start + MIN_FILE_RECORD + 19..files_start + MIN_FILE_RECORD + 23]
            .copy_from_slice(&0u32.to_le_bytes());
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        let mut bad = bytes.clone();
        bad[dirs_start..files_start].rotate_left(MIN_DIR_RECORD);
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        let arena_start = HEADER_BYTES + SIMD_CHUNK_BYTES;
        let arena_end = arena_start + snap.store.chunks().len() * SIMD_CHUNK_BYTES;
        let mut bad_prefixes = vec![b"../", b"/x/", b"x//"];
        if cfg!(windows) {
            bad_prefixes.extend([b"C:/", b"x\\/"]);
        }
        for bad_prefix in bad_prefixes {
            let mut bad = bytes.clone();
            let (chunks, _) = bad[arena_start..arena_end].as_chunks_mut::<SIMD_CHUNK_BYTES>();
            for chunk in chunks {
                if chunk.starts_with(b"ab/") {
                    chunk[..3].copy_from_slice(bad_prefix);
                }
            }
            assert!(LayerSnapshot::from_bytes(&bad).is_err(), "{bad_prefix:?}");
        }

        let mut bad = bytes.clone();
        bad[dirs_start + MIN_DIR_RECORD] = 1;
        assert!(LayerSnapshot::from_bytes(&bad).is_err());

        let mut bad = bytes;
        bad.push(0);
        assert!(LayerSnapshot::from_bytes(&bad).is_err());
    }

    #[test]
    fn layout_claims_are_checked_and_duplicate_file_records_are_rejected() {
        // A changed size can move the first file out of the indexable partition.
        let snap = snapshot(&["a", "b", "c"]);
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();
        bytes[12] = SnapshotLayout::BasePartitioned as u8;
        assert_eq!(
            LayerSnapshot::from_bytes(&bytes).unwrap().layout(),
            SnapshotLayout::Unsorted
        );

        let records = bytes.len() - 3 * MIN_FILE_RECORD;
        bytes[12] = SnapshotLayout::Sorted as u8;
        bytes[records..].rotate_right(MIN_FILE_RECORD);
        assert_eq!(
            LayerSnapshot::from_bytes(&bytes).unwrap().layout(),
            SnapshotLayout::Unsorted
        );

        // Copy the first path record over the nonadjacent final one.
        let end = bytes.len();
        bytes.copy_within(
            records + MIN_FILE_RECORD - 6..records + MIN_FILE_RECORD,
            end - 6,
        );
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
    fn label_length_must_fit_the_header() {
        let snap = LayerBuilder::new(Some(&"a".repeat(u16::MAX as usize + 1))).finish();
        let mut bytes = Vec::new();
        assert!(snap.write_to(&mut bytes).is_err());
        assert!(bytes.is_empty());
    }

    #[test]
    fn filename_offset_inside_a_char_is_rejected() {
        let snap = snapshot(&["é/x.rs"]);
        let mut bytes = Vec::new();
        snap.write_to(&mut bytes).unwrap();

        // The file record ends the buffer; its filename_offset sits right
        // after size + modified + binary.
        let record_len = 8 + 8 + 1 + 2 + 4 + 4 + 2;
        let offset_pos = bytes.len() - record_len + 17;
        assert_eq!(
            u16::from_le_bytes([bytes[offset_pos], bytes[offset_pos + 1]]),
            3
        );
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
        let invalid = LayerBuilder::new(Some(&"a".repeat(u16::MAX as usize + 1))).finish();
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
        let chunks = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
        let words = HEADER_BYTES + SIMD_CHUNK_BYTES + chunks * SIMD_CHUNK_BYTES;
        bytes[words..words + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&file, bytes).unwrap();
        // SAFETY: the test owns the file and leaves it unchanged.
        assert!(matches!(
            unsafe { LayerSnapshot::map(file) },
            Err(Error::LayerFormat("chunk index out of range"))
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
}
