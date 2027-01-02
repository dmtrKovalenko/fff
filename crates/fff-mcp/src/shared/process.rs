// Process identity for shared-mode recovery. A published identity is a pid and its start
// time; it names a process only while both still match. Signals go only to a pinned
// identity, so a reused pid never receives one.

use std::io;

use serde_json::Value;

// Start time of a process in clock ticks since boot (field 22 of /proc/<pid>/stat).
#[cfg(target_os = "linux")]
pub(super) fn process_start(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(not(target_os = "linux"))]
pub(super) fn process_start(_pid: i32) -> Option<u64> {
    None
}

// What a published identity names now: Ok(Some) the same live process, pinned; Ok(None)
// that process is gone; Err when neither can be shown. Recovery must not treat the last
// case as gone, or a successor would overlap a process it cannot see.
pub(super) fn pin(pid: &Value, start: &Value) -> io::Result<Option<Pinned>> {
    if pid.is_null() || pid.as_i64() == Some(0) {
        return Ok(None);
    }
    let pid = (pid.as_i64())
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 1)
        .ok_or_else(|| io::Error::other(format!("unusable pid {pid} in state.json")))?;
    let start = match start {
        Value::Null => None,
        start => Some(
            (start.as_u64())
                .ok_or_else(|| io::Error::other(format!("unusable start {start} in state.json")))?,
        ),
    };
    Pinned::open(pid, start)
}

// Without a pin the process can still be shown gone: no process has the pid, or the one
// that has it started at another time. Anything else cannot be told apart from it.
fn unpinned(pid: i32, start: Option<u64>, why: io::Error) -> io::Result<Option<Pinned>> {
    if let (Some(now), Some(start)) = (process_start(pid), start)
        && now != start
    {
        return Ok(None);
    }
    if unsafe { libc::kill(pid, 0) } != 0
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return Ok(None);
    }
    Err(io::Error::other(format!(
        "cannot verify process {pid}: {why}"
    )))
}

// A published process held by a pidfd. The pidfd is opened before the start time is
// checked, so the pid cannot be reused between the check and a signal.
#[cfg(target_os = "linux")]
pub(super) struct Pinned(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl Pinned {
    fn open(pid: i32, start: Option<u64>) -> io::Result<Option<Self>> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            return unpinned(pid, start, error);
        }
        let pinned = Self(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) });
        match (process_start(pid), start) {
            (Some(now), Some(start)) if now == start => Ok(Some(pinned)),
            (Some(_), Some(_)) => Ok(None),
            _ if pinned.exited() => Ok(None),
            _ => Err(io::Error::other(format!(
                "cannot verify the start time of process {pid}"
            ))),
        }
    }

    pub(super) fn signal(&self, signal: libc::c_int) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
    }

    // A pidfd becomes readable when its process exits.
    pub(super) fn exited(&self) -> bool {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, 0) };
        ready == 1
    }
}

// Without pidfds nothing can be pinned, so nothing is ever signalled: a published process
// is either shown gone or recovery fails.
#[cfg(not(target_os = "linux"))]
pub(super) enum Pinned {}

#[cfg(not(target_os = "linux"))]
impl Pinned {
    fn open(pid: i32, start: Option<u64>) -> io::Result<Option<Self>> {
        unpinned(pid, start, io::Error::other("no pidfd on this platform"))
    }

    pub(super) fn signal(&self, _: libc::c_int) {
        match *self {}
    }

    pub(super) fn exited(&self) -> bool {
        match *self {}
    }
}
