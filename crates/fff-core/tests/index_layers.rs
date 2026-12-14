use std::fs;

use fff_search::file_picker::FilePicker;
use fff_search::{
    Error, FFFQuery, FilePickerOptions, FuzzySearchOptions, LayerSnapshot, MAX_OVERLAY_LAYERS,
    PaginationArgs, QueryParser, SESSION_LAYER,
};
use tempfile::TempDir;

fn picker(base: &std::path::Path) -> FilePicker {
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base.to_string_lossy().to_string(),
        watch: false,
        enable_home_dir_scanning: true,
        ..Default::default()
    })
    .expect("create picker");

    picker.collect_files().expect("initial scan");
    picker
}

fn add(picker: &mut FilePicker, base: &std::path::Path, relative_path: &str) {
    let path = base.join(relative_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(&path, format!("contents of {relative_path}\n")).expect("write");
    picker
        .handle_create_or_modify(&path)
        .expect("index new file");
}

fn search_paths(picker: &FilePicker, query: &str) -> Vec<String> {
    let parser = QueryParser::default();
    let parsed = parser.parse(query);
    let result = picker.fuzzy_search(
        &parsed,
        None,
        FuzzySearchOptions {
            max_threads: 1,
            pagination: PaginationArgs {
                offset: 0,
                limit: 50,
            },
            ..Default::default()
        },
    );

    result
        .items
        .iter()
        .map(|item| item.relative_path(picker))
        .collect()
}

#[test]
fn watcher_files_land_in_the_session_layer() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);

    add(&mut picker, base, "src/session_only.rs");

    let session: Vec<String> = picker
        .files_in_layer(SESSION_LAYER)
        .iter()
        .map(|f| f.relative_path(&picker))
        .collect();

    assert_eq!(session, vec!["src/session_only.rs".to_string()]);
    // Layer 0 is the base scan, untouched by watcher additions.
    let base_files: Vec<String> = picker
        .files_in_layer(0)
        .iter()
        .map(|f| f.relative_path(&picker))
        .collect();
    assert_eq!(base_files, vec!["scanned.rs".to_string()]);
}

#[test]
fn path_only_entries_use_the_actual_size_for_grep() {
    use fff_search::grep::{GrepMode, GrepSearchOptions};
    let root = TempDir::new().unwrap();
    let mut picker = picker(root.path());
    fs::write(root.path().join("logged.txt"), "layerneedle").unwrap();
    fs::write(root.path().join("binary.txt"), b"layerneedle\x00").unwrap();
    let id = picker
        .import_layer(layer(&["logged.txt", "binary.txt", "missing.txt"]))
        .unwrap();
    let query = FFFQuery::parse("layerneedle", fff_search::AiGrepConfig);
    let mut options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        ..Default::default()
    };
    assert_eq!(picker.grep(&query, &options).matches.len(), 1);
    options.max_file_size = 8;
    assert!(picker.grep(&query, &options).matches.is_empty());

    let mut bytes = Vec::new();
    picker
        .export_layer(id)
        .unwrap()
        .write_to(&mut bytes)
        .unwrap();
    picker
        .import_base(LayerSnapshot::from_bytes(&bytes).unwrap(), None)
        .unwrap();
    options.max_file_size = 32;
    assert_eq!(picker.grep(&query, &options).matches.len(), 1);
}

#[cfg(unix)]
#[test]
fn path_only_grep_obeys_the_symlink_setting() {
    use fff_search::grep::{GrepMode, GrepSearchOptions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("file.txt"), "linkedneedle").unwrap();
    for follow_symlinks in [false, true] {
        let worktree = root.path().join(follow_symlinks.to_string());
        fs::create_dir(&worktree).unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: worktree.to_string_lossy().into_owned(),
            watch: false,
            follow_symlinks,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        let traverse_only = worktree.join("traverse-only");
        fs::create_dir(&traverse_only).unwrap();
        fs::write(traverse_only.join("file.txt"), "linkedneedle").unwrap();
        #[cfg(any(
            target_vendor = "apple",
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd",
            target_os = "netbsd"
        ))]
        fs::set_permissions(&traverse_only, fs::Permissions::from_mode(0o111)).unwrap();
        symlink(outside.path(), worktree.join("linked")).unwrap();
        symlink(outside.path().join("file.txt"), worktree.join("link.txt")).unwrap();
        picker
            .import_layer(layer(&[
                "linked/file.txt",
                "link.txt",
                "traverse-only/file.txt",
            ]))
            .unwrap();
        let query = FFFQuery::parse("linkedneedle", fff_search::AiGrepConfig);
        let options = GrepSearchOptions {
            mode: GrepMode::PlainText,
            ..Default::default()
        };
        let count = picker.grep(&query, &options).matches.len();
        fs::set_permissions(&traverse_only, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(count, 1 + usize::from(follow_symlinks) * 2);
    }
}

fn write(base: &std::path::Path, relative_path: &str) {
    let path = base.join(relative_path);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(&path, format!("contents of {relative_path}\n")).expect("write");
}

fn names(picker: &FilePicker, id: u8) -> Vec<String> {
    let mut names: Vec<String> = picker
        .files_in_layer(id)
        .iter()
        .filter(|f| !f.is_deleted())
        .map(|f| f.relative_path(picker))
        .collect();
    names.sort();
    names
}

fn layer(paths: &[&str]) -> LayerSnapshot {
    let tmp = TempDir::new().unwrap();
    for path in paths {
        write(tmp.path(), path);
    }
    picker(tmp.path()).export_layer(0).unwrap()
}

#[test]
fn search_resolves_paths_from_every_layer() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("alpha_scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    add(&mut picker, base, "alpha_session.rs");
    picker.import_layer(layer(&["alpha_second.rs"])).unwrap();
    picker
        .import_layer(layer(&["nested/alpha_third.rs"]))
        .expect("import layer");
    add(&mut picker, base, "nested/alpha_late.rs");

    let found = search_paths(&picker, "alpha");
    for expected in [
        "alpha_scanned.rs",
        "alpha_session.rs",
        "alpha_second.rs",
        "nested/alpha_third.rs",
        "nested/alpha_late.rs",
    ] {
        assert!(
            found.contains(&expected.to_string()),
            "{expected} missing from {found:?}"
        );
    }
}

#[test]
fn importing_past_the_limit_preserves_existing_layers_and_session() {
    let tmp = TempDir::new().unwrap();
    let mut picker = picker(tmp.path());
    add(&mut picker, tmp.path(), "shared/early.rs");
    for i in 2..=MAX_OVERLAY_LAYERS {
        let path = format!("shared/{i}.rs");
        let own = format!("dir{i}/own.rs");
        let id = picker
            .import_layer(layer(&[&path, &own, "shared/early.rs"]))
            .unwrap();
        assert_eq!(id as usize, i);
        assert_eq!(names(&picker, id), [own, path]);
    }
    assert!(matches!(
        picker.import_layer(layer(&["extra.rs"])),
        Err(Error::LayerLimit)
    ));
    add(&mut picker, tmp.path(), "shared/late.rs");
    assert_eq!(
        names(&picker, SESSION_LAYER),
        ["shared/early.rs", "shared/late.rs"]
    );
    for i in 2..=MAX_OVERLAY_LAYERS {
        let snapshot = picker.export_layer(i as u8).unwrap();
        let mut bytes = Vec::new();
        snapshot.write_to(&mut bytes).unwrap();
        let saved = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(
            saved.relative_paths().collect::<Vec<_>>(),
            [format!("dir{i}/own.rs"), format!("shared/{i}.rs")]
        );
    }
    assert!(
        picker
            .get_file_by_path(tmp.path().join("extra.rs"))
            .is_none()
    );
}

#[test]
fn grep_reads_content_from_every_layer() {
    use fff_search::grep::{GrepMode, GrepSearchOptions};

    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "nothing\n").expect("write");

    let mut picker = picker(base);
    add(&mut picker, base, "session/needle.rs");
    for id in 0..MAX_OVERLAY_LAYERS - 1 {
        let path = format!("dir{id}/needle.rs");
        write(base, &path);
        picker.import_layer(layer(&[&path])).unwrap();
    }

    let query = FFFQuery::parse("contents of", fff_search::AiGrepConfig);
    let result = picker.grep(
        &query,
        &GrepSearchOptions {
            mode: GrepMode::PlainText,
            page_limit: 50,
            smart_case: true,
            ..Default::default()
        },
    );

    assert_eq!(result.matches.len(), MAX_OVERLAY_LAYERS);
}

#[test]
fn directory_search_covers_every_layer() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    add(&mut picker, base, "widget0/file.rs");
    for i in 1..MAX_OVERLAY_LAYERS {
        picker
            .import_layer(layer(&[&format!("widget{i}/file.rs")]))
            .unwrap();
        add(&mut picker, base, &format!("widget{i}s/file.rs"));
    }

    let parser = QueryParser::default();
    let parsed = parser.parse("widget");
    let result = picker.fuzzy_search_directories(
        &parsed,
        FuzzySearchOptions {
            max_threads: 1,
            pagination: PaginationArgs {
                offset: 0,
                limit: 50,
            },
            ..Default::default()
        },
    );

    let dirs: Vec<String> = result
        .items
        .iter()
        .map(|d| d.relative_path(&picker))
        .collect();

    for i in 0..MAX_OVERLAY_LAYERS {
        let expected = format!("widget{i}/");
        assert!(dirs.contains(&expected), "{expected} missing from {dirs:?}");
    }
}

#[test]
fn detached_paths_are_checked_after_a_rescan() {
    let root = TempDir::new().unwrap();
    let mut picker = picker(root.path());
    add(&mut picker, root.path(), "virtual/escaped.rs");
    let file = picker.files_in_layer(SESSION_LAYER)[0].clone();
    let dir = picker.dirs_in_layer(SESSION_LAYER)[0].clone();
    assert_eq!(file.relative_path(&picker), "virtual/escaped.rs");
    assert_eq!(dir.relative_path(&picker), "virtual/");

    add(&mut picker, root.path(), "new/second.rs");
    let next = picker.files_in_layer(SESSION_LAYER)[1].clone();
    assert_eq!(next.relative_path(&picker), "new/second.rs");
    let next_dir = picker.dirs_in_layer(SESSION_LAYER)[1].clone();
    assert_eq!(next_dir.relative_path(&picker), "new/");

    // The rescan rebuilds the session layer, so the copies no longer resolve.
    picker.collect_files().expect("rescan");
    assert!(file.relative_path(&picker).is_empty());
    assert!(file.file_name(&picker).is_empty());
    assert!(file.dir_str(&picker).is_empty());
    assert!(
        file.absolute_path(&picker, root.path())
            .as_os_str()
            .is_empty()
    );
    assert!(dir.relative_path(&picker).is_empty());
    assert!(dir.dir_name(&picker).is_empty());
    assert!(
        dir.absolute_path(&picker, root.path())
            .as_os_str()
            .is_empty()
    );
}
