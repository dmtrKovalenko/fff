use anyhow::{Context, Result, ensure};
use fff_search::{FilePicker, FilePickerOptions, SharedFilePicker, SharedFrecency};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

pub(super) fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(2);
    let root = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    ensure!(
        args.next().is_none(),
        "usage: fff-rg --fff-serve [DIRECTORY]"
    );
    ensure!(
        root.is_dir(),
        "expected a directory, got {}",
        root.display()
    );
    let (tx, rx) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })?;
    let shared = SharedFilePicker::with_rg_index();
    FilePicker::new_with_shared_state(
        shared.clone(),
        SharedFrecency::default(),
        FilePickerOptions {
            base_path: root
                .to_str()
                .context("index root must be UTF-8")?
                .to_owned(),
            enable_content_indexing: true,
            ..Default::default()
        },
    )?;
    while !shared.wait_for_indexing_complete(Duration::from_millis(100)) {
        if rx.try_recv().is_ok() {
            shared.cancel();
            return Ok(());
        }
    }
    let socket = shared
        .read()?
        .as_ref()
        .and_then(FilePicker::bigram_index)
        .and_then(fff_search::rg::socket_path)
        .context("could not share the index, check FFF_RG_DIR and its permissions")?
        .to_owned();
    eprintln!("Sharing {} at {}", root.display(), socket.display());
    rx.recv()?;
    shared.cancel();
    shared.write()?.take();
    Ok(())
}
