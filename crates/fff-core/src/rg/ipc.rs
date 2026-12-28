use super::{MAGIC, TIMEOUT, uid};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub(super) fn prepare(stream: &UnixStream, deadline: Instant) -> io::Result<()> {
    if peer_uid(stream)? != uid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // On macOS, setsockopt can fail after the peer closes, even if data is still queued.
    stream.set_read_timeout(Some(remaining(deadline)?))?;
    stream.set_write_timeout(Some(TIMEOUT))
}

pub(super) fn send_table(stream: &mut UnixStream, file: &File, count: usize) -> io::Result<()> {
    let mut header = [0; 8];
    header[..4].copy_from_slice(&MAGIC);
    header[4..].copy_from_slice(&(count as u32).to_le_bytes());
    let fds = [file.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    control.push(SendAncillaryMessage::ScmRights(&fds));
    let n = sendmsg(
        &*stream,
        &[IoSlice::new(&header)],
        &mut control,
        SendFlags::from_bits_retain(libc::MSG_NOSIGNAL as u32),
    )?;
    if n == 0 {
        return Err(io::ErrorKind::WriteZero.into());
    }
    stream.write_all(&header[n..])
}

pub(super) fn receive_table(
    stream: &mut UnixStream,
    deadline: Instant,
) -> io::Result<(File, usize)> {
    let mut header = [0; 8];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = RecvFlags::empty();
    remaining(deadline)?;
    let msg = recvmsg(
        &*stream,
        &mut [IoSliceMut::new(&mut header)],
        &mut control,
        flags,
    )?;
    if msg.bytes == 0
        || msg
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut messages = control.drain();
    let Some(RecvAncillaryMessage::ScmRights(mut fds)) = messages.next() else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    let Some(fd) = fds.next() else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    let mode = rustix::fs::fcntl_getfl(&fd)? & rustix::fs::OFlags::ACCMODE;
    if mode != rustix::fs::OFlags::RDONLY || fds.next().is_some() || messages.next().is_some() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    read_until(stream, &mut header[msg.bytes..], deadline)?;
    if header[..4] != MAGIC {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let count = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    Ok((File::from(fd), count))
}

pub(super) fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or(io::ErrorKind::TimedOut.into())
}

pub(super) fn read_until(
    stream: &mut UnixStream,
    mut buf: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !buf.is_empty() {
        remaining(deadline)?;
        match stream.read(buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(stream)?.uid.as_raw())
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0, 0);
    // Both out pointers and the connected socket remain valid across getpeereid.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn peer_uid(_: &UnixStream) -> io::Result<u32> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptor_is_read_only_and_survives_a_disconnected_host() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        temp.write_all(b"table").unwrap();
        let table = File::open(temp.path()).unwrap();
        temp.close().unwrap();
        let (mut host, mut client) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        prepare(&client, deadline).unwrap();
        send_table(&mut host, &table, 101).unwrap();
        host.write_all(b"bitmap").unwrap();
        drop((host, table));
        let (mut received, count) = receive_table(&mut client, deadline).unwrap();
        assert_eq!(count, 101);
        assert!(
            rustix::io::fcntl_getfd(&received)
                .unwrap()
                .contains(rustix::io::FdFlags::CLOEXEC)
        );
        let mut bitmap = [0; 6];
        read_until(&mut client, &mut bitmap, deadline).unwrap();
        assert_eq!(&bitmap, b"bitmap");
        assert!(received.write_all(b"other").is_err());
        let mut bytes = Vec::new();
        received.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"table");
    }

    #[test]
    fn a_writable_descriptor_is_rejected() {
        let (mut host, mut client) = UnixStream::pair().unwrap();
        send_table(&mut host, &tempfile::tempfile().unwrap(), 2).unwrap();
        let err = receive_table(&mut client, Instant::now() + Duration::from_secs(1)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
