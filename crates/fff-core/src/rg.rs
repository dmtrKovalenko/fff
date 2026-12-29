use crate::index::BigramFilter;
use memmap2::Mmap;
use rustix::event::{PollFd, PollFlags, poll};
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tempfile::{NamedTempFile, TempPath};

mod ipc;

const MAGIC: [u8; 4] = *b"FRG1";
pub(crate) const MAX_FILES: usize = 8_000_000;
const MAX_LITERAL: usize = 64;
const TIMEOUT: Duration = Duration::from_millis(100);
const VERSION_LEN: usize = 36;
pub(crate) type Version = [u8; VERSION_LEN];
type Entry = [u8; VERSION_LEN + 4];

#[derive(Debug)]
pub(crate) struct Host {
    path: TempPath,
    _stop: UnixStream,
}

/// The socket of this index generation, if the picker opted into sharing.
pub fn socket_path(index: &BigramFilter) -> Option<&Path> {
    index.share.as_ref().map(|s| s.path.as_ref())
}

pub(crate) fn publish(
    root: &Path,
    mut index: BigramFilter,
    entries: Vec<Entry>,
) -> Arc<BigramFilter> {
    Arc::new_cyclic(|weak| {
        match Host::start(root, weak.clone(), entries) {
            Ok(host) => index.share = Some(host),
            Err(err) => tracing::warn!(%err, "could not share FFF index"),
        }
        index
    })
}

impl Host {
    fn start(root: &Path, index: Weak<BigramFilter>, mut entries: Vec<Entry>) -> io::Result<Self> {
        let dir = directory(true)?;
        entries.sort_unstable();
        let mut temp = NamedTempFile::new_in(&dir)?;
        temp.write_all(entries.as_flattened())?;
        let table = File::open(temp.path())?;
        temp.close()?;

        let (stop, wake) = UnixStream::pair()?;
        let (listener, path) = tempfile::Builder::new()
            .prefix(&key(&root.canonicalize()?))
            .make_in(dir, |path| UnixListener::bind(path))?
            .into_parts();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        std::thread::Builder::new()
            .name("fff-rg".into())
            .spawn(move || {
                Self::listen(&listener, &wake, &index, &table);
            })?;
        Ok(Self { path, _stop: stop })
    }

    fn listen(
        listener: &UnixListener,
        wake: &UnixStream,
        index: &Weak<BigramFilter>,
        table: &File,
    ) {
        let mut fds = [
            PollFd::new(listener, PollFlags::IN),
            PollFd::new(wake, PollFlags::IN),
        ];
        loop {
            match poll(&mut fds, None) {
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => return,
                Ok(_) if !fds[1].revents().is_empty() => return,
                Ok(_) => {}
            }
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            if let Err(err) = Self::respond(&mut stream, index, table) {
                tracing::debug!(%err, "fff-rg request declined");
            }
        }
    }

    fn respond(
        stream: &mut UnixStream,
        index: &Weak<BigramFilter>,
        table: &File,
    ) -> io::Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        ipc::prepare(stream, deadline)?;
        let mut header = [0; 5];
        ipc::read_until(stream, &mut header, deadline)?;
        let len = header[4] as usize;
        if header[..4] != MAGIC || !(2..=MAX_LITERAL).contains(&len) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut literal = [0; MAX_LITERAL];
        ipc::read_until(stream, &mut literal[..len], deadline)?;
        if !literal[..len].iter().all(|b| (32..=126).contains(b)) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let Some(index) = index.upgrade() else {
            return Ok(());
        };
        let Some(candidates) = index.query(&literal[..len]) else {
            return Ok(());
        };
        let count = index.file_count();
        drop(index);

        ipc::send_table(stream, table, count)?;
        let mut bits = Vec::with_capacity(candidates.len() * 8);
        for word in candidates {
            bits.extend_from_slice(&word.to_le_bytes());
        }
        stream.write_all(&bits)
    }
}

/// Per-query candidates and the immutable file versions covered by the live index.
#[derive(Debug)]
pub struct Filter {
    table: Mmap,
    bits: Vec<u8>,
    count: usize,
}

impl Filter {
    /// Use the selected picker, or discover the nearest one covering the search root.
    pub fn connect(root: &Path, literal: &[u8]) -> Option<Self> {
        if literal.len() < 2 || std::env::var_os("FFF_RG_NO_INDEX").is_some() {
            return None;
        }
        let (dir, sockets) = if let Some(socket) = std::env::var_os("FFF_RG_SOCKET") {
            let path = Path::new(&socket);
            let dir = path.parent()?;
            check_directory(dir, false).ok()?;
            (dir.to_owned(), vec![path.file_name()?.to_owned()])
        } else {
            let dir = directory(false).ok()?;
            let sockets = fs::read_dir(&dir)
                .ok()?
                .take(4096)
                .flatten()
                .map(|socket| socket.file_name())
                .collect();
            (dir, sockets)
        };
        let root = root.canonicalize().ok()?;
        let deadline = Instant::now() + TIMEOUT;
        let literal = &literal[..literal.len().min(MAX_LITERAL)];
        for ancestor in root.ancestors() {
            let prefix = key(ancestor);
            for socket in &sockets {
                if !socket.as_bytes().starts_with(prefix.as_bytes()) {
                    continue;
                }
                if Instant::now() >= deadline {
                    return None;
                }
                match Self::request(&dir.join(socket), literal, deadline) {
                    Ok(filter) => return Some(filter),
                    Err(err) => tracing::debug!(%err, "live FFF index unavailable"),
                }
            }
        }
        None
    }

    fn request(path: &Path, literal: &[u8], deadline: Instant) -> io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_socket() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let sock = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        sock.connect_timeout(&socket2::SockAddr::unix(path)?, ipc::remaining(deadline)?)?;
        let mut stream = UnixStream::from(std::os::fd::OwnedFd::from(sock));
        ipc::prepare(&stream, deadline)?;
        let mut req = Vec::with_capacity(5 + literal.len());
        req.extend_from_slice(&MAGIC);
        req.push(literal.len() as u8);
        req.extend_from_slice(literal);
        stream.write_all(&req)?;
        let (file, count) = ipc::receive_table(&mut stream, deadline)?;
        let meta = file.metadata()?;
        let bytes = meta.len();
        if !meta.is_file()
            || meta.uid() != uid()
            || meta.nlink() != 0
            || bytes == 0
            || bytes % size_of::<Entry>() as u64 != 0
            || count > MAX_FILES
            || bytes > (count * size_of::<Entry>()) as u64
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bits = vec![0; count.div_ceil(64) * 8];
        ipc::read_until(&mut stream, &mut bits, deadline)?;
        // The owner-only host unlinks the table and closes its writer before sharing it.
        let table = unsafe { Mmap::map(&file)? };
        Ok(Self { table, bits, count })
    }

    /// True only for a complete, unchanged file which cannot contain the requested literal.
    pub fn excludes(&self, ino: u64, path: &Path) -> bool {
        let (entries, _) = self.table.as_chunks::<{ size_of::<Entry>() }>();
        let Ok(i) =
            entries.binary_search_by_key(&ino, |e| u64::from_be_bytes(e[..8].try_into().unwrap()))
        else {
            return false;
        };
        let id = u32::from_le_bytes(entries[i][VERSION_LEN..].try_into().unwrap()) as usize;
        if id >= self.count || self.bits[id / 8] & (1 << (id % 8)) != 0 {
            return false;
        }
        // A picker may have different access rights, and its watcher may not have run yet.
        let Some(current) = fs::metadata(path).ok().and_then(|m| version(&m)) else {
            return false;
        };
        current == entries[i][..VERSION_LEN] && can_read(path)
    }
}

pub(crate) fn version(m: &Metadata) -> Option<Version> {
    if !m.is_file()
        || m.ino() == 0
        || m.ctime_nsec() == 0
        || m.len() > crate::constants::MAX_INDEXABLE_FILE_SIZE as u64
    {
        return None;
    }
    let ctime = m
        .ctime()
        .checked_mul(1_000_000_000)?
        .checked_add(m.ctime_nsec())?;
    let mtime = m
        .mtime()
        .checked_mul(1_000_000_000)?
        .checked_add(m.mtime_nsec())?;
    let mut key = [0; VERSION_LEN];
    key[..8].copy_from_slice(&m.ino().to_be_bytes());
    key[8..16].copy_from_slice(&m.dev().to_be_bytes());
    key[16..24].copy_from_slice(&ctime.to_be_bytes());
    key[24..32].copy_from_slice(&mtime.to_be_bytes());
    key[32..].copy_from_slice(&(m.len() as u32).to_be_bytes());
    Some(key)
}

pub(crate) fn entry(version: Version, index: usize) -> Entry {
    let mut entry = [0; size_of::<Entry>()];
    entry[..VERSION_LEN].copy_from_slice(&version);
    entry[VERSION_LEN..].copy_from_slice(&(index as u32).to_le_bytes());
    entry
}

fn key(root: &Path) -> String {
    let hash = blake3::hash(root.as_os_str().as_bytes());
    format!("{}.", &hash.to_hex()[..16])
}

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(not(target_os = "android"))]
fn can_read(path: &Path) -> bool {
    use rustix::fs::{Access, AtFlags, CWD, accessat};
    accessat(CWD, path, Access::READ_OK, AtFlags::EACCESS).is_ok()
}

#[cfg(target_os = "android")]
fn can_read(path: &Path) -> bool {
    // Android lacks AT_EACCESS. Check the caller's effective permissions by opening the file.
    File::open(path).is_ok()
}

fn directory(create: bool) -> io::Result<PathBuf> {
    let dir = std::env::var_os("FFF_RG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/fff-rg-{}", uid())));
    check_directory(&dir, create)?;
    Ok(dir)
}

fn check_directory(dir: &Path, create: bool) -> io::Result<()> {
    if !dir.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if create
        && let Err(err) = fs::DirBuilder::new().mode(0o700).create(dir)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(err);
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
