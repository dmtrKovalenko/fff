use std::fs;
use std::path::Path;
use std::time::Duration;

use fff_search::file_picker::FilePicker;
use fff_search::{FilePickerOptions, SharedFilePicker, SharedFrecency};

const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn configured_binary_extensions_survive_scans_and_incremental_updates() {
    let dir = tempfile::tempdir().unwrap();
    let base = fff_search::path_utils::canonicalize(dir.path()).unwrap();
    let initial = base.join("asset.PAF");
    let added = base.join("new.paf");
    let control = base.join("control.txt");
    for path in [&initial, &added, &control] {
        fs::write(path, "plain text with no NUL byte").unwrap();
    }
    fs::write(base.join("default.bin"), "also no NUL").unwrap();

    let shared = SharedFilePicker::default();
    let frecency = SharedFrecency::noop();
    #[cfg(target_os = "linux")]
    let opens = watch_opens(&initial);
    FilePicker::new_with_shared_state_and_scan_options(
        shared.clone(),
        frecency.clone(),
        FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            enable_content_indexing: true,
            watch: false,
            ..Default::default()
        },
        Default::default(),
        &[".paf".into(), "PAF".into()],
    )
    .unwrap();
    assert!(shared.wait_for_indexing_complete(TIMEOUT));

    let assert_binary = |path: &Path, expected| {
        let guard = shared.read().unwrap();
        let file = guard.as_ref().unwrap().get_file_by_path(path).unwrap();
        assert_eq!(file.is_binary(), expected, "{}", path.display());
    };
    assert_binary(&initial, true);
    assert_binary(&control, false);
    assert_binary(&base.join("default.bin"), true);

    // Observe the addition directly without racing an OS watcher.
    let later = base.join("later.PAF");
    fs::rename(&added, &later).unwrap();
    #[cfg(target_os = "linux")]
    let later_opens = watch_opens(&later);
    {
        let mut guard = shared.write().unwrap();
        let picker = guard.as_mut().unwrap();
        assert!(picker.handle_create_or_modify(&later).unwrap().is_binary());
        assert!(picker.handle_create_or_modify(&later).unwrap().is_binary());
    }
    shared.trigger_full_rescan_async(&frecency).unwrap();
    assert!(shared.wait_for_indexing_complete(TIMEOUT));
    assert_binary(&initial, true);
    assert_binary(&later, true);
    #[cfg(target_os = "linux")]
    for fd in [opens, later_opens] {
        use std::io::Read;
        let err = fs::File::from(fd).read(&mut [0; 1024]).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::WouldBlock,
            "binary file was opened"
        );
    }
}

#[cfg(target_os = "linux")]
fn watch_opens(path: &Path) -> std::os::fd::OwnedFd {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    assert!(raw >= 0, "{}", std::io::Error::last_os_error());
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let watch = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), libc::IN_OPEN) };
    assert!(watch >= 0, "{}", std::io::Error::last_os_error());
    fd
}
