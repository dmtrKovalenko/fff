use fff_search::file_picker::{FFFMode, FilePicker};
use fff_search::{FilePickerOptions, SharedFilePicker, SharedFrecency};
use std::path::Path;
use std::time::Duration;

pub(super) fn indexed_picker(
    base: &Path,
    enable_mmap_cache: bool,
) -> (SharedFilePicker, SharedFrecency) {
    let picker = SharedFilePicker::default();
    let frecency = SharedFrecency::default();
    FilePicker::new_with_shared_state(
        picker.clone(),
        frecency.clone(),
        FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            enable_mmap_cache,
            enable_content_indexing: true,
            mode: FFFMode::Neovim,
            watch: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(picker.wait_for_indexing_complete(Duration::from_secs(30)));
    assert!(
        picker
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .bigram_index()
            .is_some()
    );
    (picker, frecency)
}
