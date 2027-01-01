#[cfg(unix)]
mod imp {
    pub struct ParentWatcher {
        ppid: u32,
    }

    impl ParentWatcher {
        pub fn new() -> Option<Self> {
            let ppid = std::os::unix::process::parent_id();
            // ppid <= 1 means we were spawned by init and can't detect death
            (ppid > 1).then_some(Self { ppid })
        }

        pub fn parent_pid(&self) -> u32 {
            self.ppid
        }

        // When the parent dies the kernel reparents us, so getppid() changes.
        // Race-free and immune to PID reuse, unlike kill(ppid, 0).
        pub fn parent_alive(&self) -> bool {
            std::os::unix::process::parent_id() == self.ppid
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32, Process32First, Process32Next, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    pub struct ParentWatcher {
        handle: OwnedHandle,
        ppid: u32,
    }

    impl ParentWatcher {
        pub fn new() -> Option<Self> {
            let ppid = parent_pid_of_current()?;
            // SAFETY: a non-null OpenProcess result transfers one owned handle.
            let handle = unsafe {
                let raw = OpenProcess(PROCESS_SYNCHRONIZE, 0, ppid);
                if raw.is_null() {
                    return None;
                }
                OwnedHandle::from_raw_handle(raw)
            };
            Some(Self { handle, ppid })
        }

        pub fn parent_pid(&self) -> u32 {
            self.ppid
        }

        pub fn parent_alive(&self) -> bool {
            // SAFETY: the process handle stays open for the duration of the wait.
            unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
        }
    }

    fn parent_pid_of_current() -> Option<u32> {
        let current = std::process::id();
        let mut entry = PROCESSENTRY32 {
            dwSize: size_of::<PROCESSENTRY32>() as u32,
            ..Default::default()
        };
        // SAFETY: we own the successful snapshot and pass a writable, correctly sized entry.
        unsafe {
            let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if raw == INVALID_HANDLE_VALUE {
                return None;
            }
            let snapshot = OwnedHandle::from_raw_handle(raw);
            let mut found = Process32First(snapshot.as_raw_handle(), &mut entry);
            while found != 0 {
                if entry.th32ProcessID == current {
                    return Some(entry.th32ParentProcessID);
                }
                found = Process32Next(snapshot.as_raw_handle(), &mut entry);
            }
        }
        None
    }
}

pub use imp::ParentWatcher;
