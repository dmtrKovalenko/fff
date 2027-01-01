use std::fs;

use fff_search::file_picker::FilePicker;
use fff_search::{
    FilePickerOptions, FuzzySearchOptions, LayerSnapshot, PaginationArgs, QueryParser,
    SESSION_LAYER,
};
use tempfile::TempDir;

fn unscanned(base: &std::path::Path) -> FilePicker {
    FilePicker::new(FilePickerOptions {
        base_path: base.to_string_lossy().to_string(),
        watch: false,
        enable_home_dir_scanning: true,
        ..Default::default()
    })
    .expect("create picker")
}

fn picker(base: &std::path::Path) -> FilePicker {
    let mut picker = unscanned(base);
    picker.collect_files().expect("initial scan");
    picker
}

fn live_paths(picker: &FilePicker) -> Vec<String> {
    let mut paths: Vec<String> = picker
        .get_files()
        .iter()
        .filter(|f| !f.is_deleted())
        .map(|f| f.relative_path(picker))
        .collect();
    paths.sort();
    paths
}

#[test]
fn deleted_directories_stay_absent_after_snapshot_round_trip() {
    let root = TempDir::new().unwrap();
    for dir in ["aaa", "zzz"] {
        fs::create_dir(root.path().join(dir)).unwrap();
        fs::write(root.path().join(dir).join("file.txt"), "text").unwrap();
    }
    let mut source = picker(root.path());
    source.remove_all_files_in_dir(root.path().join("aaa"));
    let id = source.import_layer(snapshot(&["gone/file.txt"])).unwrap();
    source.remove_all_files_in_dir(root.path().join("gone"));
    let base = source.export_layer(0).unwrap();
    let overlay = source.export_layer(id).unwrap();
    let mut restored = unscanned(root.path());
    for (snapshot, is_base) in [(base, true), (overlay, false)] {
        let mut bytes = Vec::new();
        snapshot.write_to(&mut bytes).unwrap();
        let removed = if is_base { "aaa/" } else { "gone/" };
        assert!(
            !bytes
                .windows(removed.len())
                .any(|w| w == removed.as_bytes())
        );
        let snapshot = LayerSnapshot::from_bytes(&bytes).unwrap();
        if is_base {
            restored.import_base(snapshot, None).unwrap();
        } else {
            restored.import_layer(snapshot).unwrap();
        }
    }
    assert_eq!(live_paths(&restored), ["zzz/file.txt"]);
    let dirs: Vec<_> = restored
        .get_dirs()
        .iter()
        .map(|dir| dir.relative_path(&restored))
        .collect();
    assert!(!dirs.contains(&"aaa/".to_string()));
    assert!(!dirs.contains(&"gone/".to_string()));
    assert!(dirs.contains(&"zzz/".to_string()));
}

fn layer_paths(picker: &FilePicker, layer: u8) -> Vec<String> {
    picker
        .files_in_layer(layer)
        .iter()
        .filter(|f| !f.is_deleted())
        .map(|f| f.relative_path(picker))
        .collect()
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
                limit: 100,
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

fn search_dirs(picker: &FilePicker, query: &str) -> Vec<String> {
    let parser = QueryParser::default();
    let parsed = parser.parse(query);
    let result = picker.fuzzy_search_directories(
        &parsed,
        FuzzySearchOptions {
            max_threads: 1,
            pagination: PaginationArgs {
                offset: 0,
                limit: 100,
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

fn snapshot(paths: &[impl AsRef<str>]) -> LayerSnapshot {
    let tmp = TempDir::new().unwrap();
    for path in paths {
        let path = tmp.path().join(path.as_ref());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "data").unwrap();
    }
    picker(tmp.path()).export_layer(0).unwrap()
}

#[test]
fn subtree_removal_uses_parent_directories_across_layers_and_recreations() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let mut files = unscanned(base);
    files
        .import_base(snapshot(&["root.txt", "a/base.txt", "aa/kept.txt"]), None)
        .unwrap();
    files
        .import_layer(snapshot(&["a/shared.txt", "a/deep/new.txt", "z/kept.txt"]))
        .unwrap();
    let path = base.join("a/local/session.txt");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "session").unwrap();
    files.handle_create_or_modify(&path).unwrap();
    assert_eq!(files.live_file_count(), 7);

    let dir = base.join("a");
    assert_eq!(files.remove_all_files_in_dir(&dir), 4);
    assert_eq!(files.remove_all_files_in_dir(&dir), 0);
    assert_eq!(
        live_paths(&files),
        ["aa/kept.txt", "root.txt", "z/kept.txt"]
    );
    files.handle_create_or_modify(&path).unwrap();
    assert_eq!(files.remove_all_files_in_dir(&dir), 1);
    assert_eq!(files.remove_all_files_in_dir(base), 3);
    assert_eq!(files.live_file_count(), 0);
    assert!(live_paths(&files).is_empty());
}

#[test]
fn imported_partitions_survive_skipped_paths_and_remapped_parents() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("m")).unwrap();
    fs::write(root.join("m/shared.txt"), "base").unwrap();
    fs::write(root.join("m/a.png"), "base").unwrap();
    let mut target = picker(root);
    let kept = ["a/kept.rs", "m/z.rs", "a/first.png", "z/tail.png"];
    let id = target
        .import_layer(snapshot(&[
            "m/shared.txt",
            "m/a.png",
            kept[0],
            kept[1],
            kept[2],
            kept[3],
        ]))
        .unwrap();

    let check = |picker: &FilePicker| {
        for path in kept {
            assert!(picker.get_file_by_path(root.join(path)).is_some(), "{path}");
        }
        let layer = picker.export_layer(id).unwrap();
        assert_eq!(layer.indexable_count(), 2);
        assert!(layer.relative_paths().eq(kept));
    };
    check(&target);
    target.collect_files().unwrap();
    check(&target);
}

#[test]
fn imported_layer_is_searchable_and_sealed_lookups_work() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let paths: Vec<_> = (0..3000)
        .map(|i| format!("out/pkg{}/mod{i}.ts", i % 11))
        .collect();
    let snapshot = snapshot(&paths);
    assert_eq!(snapshot.file_count(), 3000);

    let mut picker = picker(base);
    let layer = picker.import_layer(snapshot).expect("import");
    assert_eq!(layer, SESSION_LAYER + 1);
    assert_eq!(layer_paths(&picker, layer).len(), 3000);

    let found = search_paths(&picker, "mod2999");
    assert!(
        found.contains(&"out/pkg7/mod2999.ts".to_string()),
        "{found:?}"
    );
    assert!(search_dirs(&picker, "pkg10").contains(&"out/pkg10/".to_string()));

    // Sorted sealed layers resolve paths by binary search, e.g. for the
    // watcher re-touching a file that lives there.
    let path = base.join("out/pkg7/mod2999.ts");
    fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
    fs::write(&path, "changed\n").expect("write");
    picker
        .handle_create_or_modify(&path)
        .expect("update indexed file");
    assert_eq!(layer_paths(&picker, layer).len(), 3000);
    assert!(picker.files_in_layer(SESSION_LAYER).is_empty());
    assert_eq!(
        search_paths(&picker, "mod2999")
            .iter()
            .filter(|p| p.as_str() == "out/pkg7/mod2999.ts")
            .count(),
        1
    );
    assert_eq!(
        picker.get_file_by_path(&path).map(|f| f.size),
        Some("changed\n".len() as u64)
    );

    // A brand new file lands in the session layer and never touches the import.
    let fresh = base.join("out/pkg0/new.ts");
    fs::create_dir_all(fresh.parent().unwrap()).expect("mkdir");
    fs::write(&fresh, "new\n").expect("write");
    picker
        .handle_create_or_modify(&fresh)
        .expect("update indexed file");
    assert_eq!(layer_paths(&picker, layer).len(), 3000);
    assert_eq!(layer_paths(&picker, SESSION_LAYER), ["out/pkg0/new.ts"]);
    assert!(picker.remove_file_by_path(&path));
    picker.handle_create_or_modify(&path).unwrap();
    assert_eq!(picker.files_in_layer(SESSION_LAYER).len(), 1);
    assert_eq!(layer_paths(&picker, layer).len(), 3000);
    assert_eq!(
        picker
            .export_layer(SESSION_LAYER)
            .unwrap()
            .relative_paths()
            .collect::<Vec<_>>(),
        ["out/pkg0/new.ts"]
    );
}

#[test]
fn grammar_survives_snapshot_import_and_a_rescan() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("base.ml"), "let base = 1").unwrap();
    let path = "lib/needle.ml";
    let mut bytes = Vec::new();
    snapshot(&[path]).write_to(&mut bytes).unwrap();

    let mut target = picker(root.path());
    let base = target
        .get_file_by_path(root.path().join("base.ml"))
        .unwrap();
    assert!(!base.is_overflow());
    let id = target
        .import_layer(LayerSnapshot::from_bytes(&bytes).unwrap())
        .unwrap();
    assert_eq!(id, 2);
    for rescan in [false, true] {
        if rescan {
            target.collect_files().expect("rescan");
        }
        let file = target.get_file_by_path(root.path().join(path)).unwrap();
        assert_eq!(layer_paths(&target, id), [path]);
        assert!(file.is_overflow());
        assert_eq!(file.relative_path(&target), path);
        assert!(file.is_definition_match("let needle = 1", &[(4, 10)]));
    }
}

#[test]
fn overlay_round_trips_through_a_file() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    let paths: Vec<String> = (0..500)
        .map(|i| format!("cache/{}/x{i}.js", i % 5))
        .collect();
    let layer = picker.import_layer(snapshot(&paths)).unwrap();

    let file = tmp.path().join("layer.fff");
    let written = picker.save_layer(layer, &file).expect("save");
    assert_eq!(written, fs::metadata(&file).expect("meta").len());

    let loaded = LayerSnapshot::load(&file).expect("load");
    assert_eq!(loaded.indexable_count(), 500);
    assert_eq!(loaded.file_count(), 500);
    let mut loaded_paths: Vec<String> = loaded.relative_paths().collect();
    loaded_paths.sort();
    let mut expected = paths.clone();
    expected.sort();
    assert_eq!(loaded_paths, expected);

    let mut fresh = self::picker(base);
    let id = fresh.import_layer(loaded).expect("import");
    assert_eq!(layer_paths(&fresh, id).len(), 500);
    assert!(search_paths(&fresh, "x499").contains(&"cache/4/x499.js".to_string()));
}

#[test]
fn base_scan_round_trips_through_a_file() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    for i in 0..200 {
        let path = base.join(format!("src/m{}/file{i}.rs", i % 7));
        fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
        fs::write(&path, format!("fn f{i}() {{}}\n")).expect("write");
    }
    fs::write(base.join("logo.png"), b"\x89PNG").expect("write");

    let scanned = picker(base);
    let snapshot = scanned.export_layer(0).expect("export base");
    assert_eq!(snapshot.indexable_count(), 200);
    assert_eq!(snapshot.file_count(), 201);

    let file = tmp.path().join("base.fff");
    snapshot.save(&file).expect("save");
    let loaded = LayerSnapshot::load(&file).expect("load");

    let mut restored = FilePicker::new(FilePickerOptions {
        base_path: base.to_string_lossy().to_string(),
        watch: false,
        enable_home_dir_scanning: true,
        ..Default::default()
    })
    .expect("create picker");
    restored.import_base(loaded, None).expect("import base");

    assert_eq!(live_paths(&restored), live_paths(&scanned));
    let dirs: Vec<String> = restored
        .get_dirs()
        .iter()
        .map(|d| d.relative_path(&restored))
        .collect();
    assert!(dirs.contains(&"src/m6/".to_string()), "{dirs:?}");
    assert_eq!(
        search_paths(&restored, "file199"),
        search_paths(&scanned, "file199")
    );
    assert!(
        restored
            .get_file_by_path(base.join("logo.png"))
            .expect("png")
            .is_binary()
    );

    // The restored base behaves like a scanned one for watcher updates.
    let created = base.join("src/m0/new.rs");
    fs::write(&created, "new\n").expect("write");
    restored
        .handle_create_or_modify(&created)
        .expect("index new file after restore");
    assert_eq!(layer_paths(&restored, SESSION_LAYER), vec!["src/m0/new.rs"]);
}

#[test]
fn restored_base_reads_from_the_linked_worktree() {
    let tmp = TempDir::new().unwrap();
    let primary = tmp.path().join("primary");
    let linked = tmp.path().join("linked");
    let repository = git2::Repository::init(&primary).unwrap();
    fs::write(primary.join("shared.rs"), "primary contents\n").unwrap();
    let mut index = repository.index().unwrap();
    index.add_path(std::path::Path::new("shared.rs")).unwrap();
    index.write().unwrap();
    let tree = repository.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("FFF Test", "test@example.invalid").unwrap();
    repository
        .commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
        .unwrap();
    repository.worktree("linked", &linked, None).unwrap();
    fs::write(linked.join("shared.rs"), "linked contents!\n").unwrap();

    let file = tmp.path().join("base.fff");
    picker(&primary)
        .export_layer(0)
        .unwrap()
        .save(&file)
        .unwrap();
    let snapshot = LayerSnapshot::load(&file).unwrap();
    let mut primary_picker = FilePicker::new(FilePickerOptions {
        base_path: primary.to_str().unwrap().to_owned(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    primary_picker.import_base(snapshot.clone(), None).unwrap();
    let mut restored = FilePicker::new(FilePickerOptions {
        base_path: linked.to_str().unwrap().to_owned(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    restored.import_base(snapshot, None).unwrap();
    let hit = restored.get_file_by_path(linked.join("shared.rs")).unwrap();
    let resolved = hit.absolute_path(&restored, restored.base_path());
    assert_eq!(fs::read_to_string(resolved).unwrap(), "linked contents!\n");
    assert!(
        restored
            .get_file_by_path(primary.join("shared.rs"))
            .is_none()
    );
    assert_eq!(search_paths(&restored, "shared.rs"), vec!["shared.rs"]);
    assert!(restored.remove_file_by_path(linked.join("shared.rs")));
    assert!(search_paths(&restored, "shared.rs").is_empty());
    assert_eq!(
        search_paths(&primary_picker, "shared.rs"),
        vec!["shared.rs"]
    );
}

#[test]
fn export_base_before_scan_is_none_and_unknown_layer_fails() {
    let tmp = TempDir::new().expect("tempdir");
    let picker = FilePicker::new(FilePickerOptions {
        base_path: tmp.path().to_string_lossy().to_string(),
        watch: false,
        enable_home_dir_scanning: true,
        ..Default::default()
    })
    .expect("create picker");

    assert!(picker.export_layer(0).is_none());
    assert!(picker.save_layer(42, tmp.path().join("x.fff")).is_err());
}

#[cfg(any(feature = "libgit2", feature = "gitoxide"))]
#[test]
fn a_rescan_applies_git_status_to_the_base_file_that_replaced_an_import() {
    let tmp = TempDir::new().unwrap();
    let repo = git2::Repository::init(tmp.path()).unwrap();
    let mut picker = picker(tmp.path());
    let layer = picker.import_layer(snapshot(&["tracked.rs"])).unwrap();
    let path = tmp.path().join("tracked.rs");
    fs::write(&path, "original").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new("tracked.rs")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("FFF Test", "test@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
        .unwrap();
    fs::write(&path, "different length").unwrap();

    picker.collect_files().unwrap();
    assert!(picker.files_in_layer(layer).is_empty());
    let row = picker.get_file_by_path(&path).unwrap();
    assert!(
        row.git_status
            .unwrap()
            .contains(fff_search::git::Status::WT_MODIFIED)
    );
}

#[test]
fn rescans_keep_only_imported_paths_missing_from_the_base() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("generated.rs");
    let mut picker = picker(tmp.path());
    let layer = picker
        .import_layer(snapshot(&["generated.rs", "virtual.rs"]))
        .unwrap();

    fs::write(&path, "fn main() {}").unwrap();
    picker.collect_files().unwrap();
    assert_eq!(layer_paths(&picker, 0), ["generated.rs"]);
    assert_eq!(layer_paths(&picker, layer), ["virtual.rs"]);
    assert_eq!(search_paths(&picker, "generated"), ["generated.rs"]);
    assert_eq!(picker.export_layer(layer).unwrap().file_count(), 1);

    fs::remove_file(&path).unwrap();
    picker.collect_files().unwrap();
    assert!(search_paths(&picker, "generated").is_empty());
    assert_eq!(layer_paths(&picker, layer), ["virtual.rs"]);
}

#[test]
fn rescans_keep_the_arena_of_a_layer_with_foreign_parents_the_same_size() {
    let tmp = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    for i in 0..50 {
        let dir = tmp.path().join(format!("dir{i}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("real.rs"), "").unwrap();
    }
    let mut picker = picker(tmp.path());
    let paths: Vec<String> = (0..50).map(|i| format!("dir{i}/virtual.rs")).collect();
    let layer = picker.import_layer(snapshot(&paths)).unwrap();

    let mut sizes = Vec::new();
    for round in 0..4 {
        let info = picker.layers();
        let arena = info.iter().find(|l| l.id == layer).unwrap().arena_bytes;
        let file = out.path().join(format!("{round}.fff"));
        sizes.push((arena, picker.save_layer(layer, &file).unwrap()));
        picker.collect_files().unwrap();
    }

    assert!(sizes.windows(2).all(|w| w[0] == w[1]), "{sizes:?}");
    assert_eq!(layer_paths(&picker, layer).len(), 50);
}

#[cfg(unix)]
#[test]
fn a_saved_base_with_names_windows_cannot_store_loads_on_unix() {
    let tmp = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    for name in [r"a\b.rs", "c:x.rs", "ok.rs"] {
        fs::write(tmp.path().join(name), "").unwrap();
    }
    let scanned = picker(tmp.path());
    let file = out.path().join("base.fff");
    scanned.save_layer(0, &file).unwrap();

    let mut restored = FilePicker::new(FilePickerOptions {
        base_path: tmp.path().to_string_lossy().to_string(),
        watch: false,
        enable_home_dir_scanning: true,
        ..Default::default()
    })
    .unwrap();
    restored
        .import_base(LayerSnapshot::load(&file).unwrap(), None)
        .unwrap();
    assert_eq!(live_paths(&restored), live_paths(&scanned));
    assert_eq!(live_paths(&restored).len(), 3);
}

#[cfg(target_endian = "little")]
#[test]
fn mapped_picker_uses_the_saved_paths_and_current_file_contents() {
    use fff_search::{AiGrepConfig, FFFQuery, GrepSearchOptions, SharedFilePicker, SharedFrecency};
    let root = TempDir::new().unwrap();
    let output = TempDir::new().unwrap();
    fs::write(root.path().join("old.txt"), "x").unwrap();
    let file = output.path().join("base.fff");
    picker(root.path()).save_layer(0, &file).unwrap();
    fs::write(root.path().join("old.txt"), "contents grew: NeedleHere").unwrap();
    fs::write(root.path().join("late.txt"), "NeedleHere").unwrap();
    let shared = SharedFilePicker::default();
    // SAFETY: the index lives in a private tempdir and stays immutable.
    let snapshot = unsafe { LayerSnapshot::map(&file) }.unwrap();
    FilePicker::new_from_snapshot(
        shared.clone(),
        &SharedFrecency::default(),
        FilePickerOptions {
            base_path: root.path().to_string_lossy().into_owned(),
            ..Default::default()
        },
        snapshot,
    )
    .unwrap();
    let guard = shared.read().unwrap();
    let picker = guard.as_ref().unwrap();
    assert_eq!(live_paths(picker), ["old.txt"]);
    assert_eq!(picker.get_scan_progress().scanned_files_count, 1);
    let query = FFFQuery::parse("NeedleHere", AiGrepConfig);
    assert_eq!(
        picker
            .grep(&query, &GrepSearchOptions::default())
            .matches
            .len(),
        1
    );
    #[cfg(unix)]
    {
        fs::remove_file(root.path().join("old.txt")).unwrap();
        std::os::unix::fs::symlink(root.path().join("late.txt"), root.path().join("old.txt"))
            .unwrap();
        assert!(
            picker
                .grep(&query, &GrepSearchOptions::default())
                .matches
                .is_empty()
        );
    }
}

#[cfg(unix)]
#[test]
fn restored_grep_skips_symlinks_when_the_target_scan_does() {
    let source = TempDir::new().unwrap();
    let target = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::create_dir(source.path().join("nested")).unwrap();
    fs::write(source.path().join("nested/a.txt"), "1234567890").unwrap();
    fs::write(outside.path().join("a.txt"), "NeedleHere").unwrap();
    std::os::unix::fs::symlink(outside.path(), target.path().join("nested")).unwrap();

    assert_eq!(
        fresh_and_restored_grep_counts(source.path(), target.path()),
        (0, 0)
    );
}

#[test]
fn restored_grep_finds_a_match_past_the_saved_file_length() {
    let source = TempDir::new().unwrap();
    let target = TempDir::new().unwrap();
    fs::write(source.path().join("a.txt"), "tiny").unwrap();
    fs::write(target.path().join("a.txt"), "tiny plus NeedleHere").unwrap();

    assert_eq!(
        fresh_and_restored_grep_counts(source.path(), target.path()),
        (1, 1)
    );
}

fn fresh_and_restored_grep_counts(
    source: &std::path::Path,
    target: &std::path::Path,
) -> (usize, usize) {
    use fff_search::grep::{GrepMode, GrepSearchOptions};
    let snapshot = picker(source).export_layer(0).unwrap();
    let fresh = picker(target);
    let mut restored = unscanned(target);
    restored.import_base(snapshot, None).unwrap();
    let query = fff_search::FFFQuery::parse("NeedleHere", fff_search::AiGrepConfig);
    let options = GrepSearchOptions {
        mode: GrepMode::PlainText,
        page_limit: 50,
        ..Default::default()
    };
    (
        fresh.grep(&query, &options).matches.len(),
        restored.grep(&query, &options).matches.len(),
    )
}

#[test]
fn restored_binary_hints_do_not_hide_current_text() {
    use fff_search::{
        AiGrepConfig, FFFQuery,
        grep::{GrepMode, GrepSearchOptions},
    };
    let root = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    let path = out.path().join("saved.fff");
    let source = TempDir::new().unwrap();
    for name in ["changed.rs", "still.png", "actual.rs", "settings.blp"] {
        fs::write(source.path().join(name), b"binary\0").unwrap();
    }
    let source = picker(source.path());
    for name in ["changed.rs", "actual.rs"] {
        let path = source
            .get_files()
            .iter()
            .find(|f| f.relative_path(&source) == name)
            .unwrap();
        path.set_binary(true);
    }
    source.save_layer(0, &path).unwrap();
    fs::write(root.path().join("changed.rs"), "needle").unwrap();
    fs::write(root.path().join("still.png"), "needle").unwrap();
    fs::write(root.path().join("actual.rs"), b"needle\0").unwrap();
    let query = FFFQuery::parse("needle", AiGrepConfig);
    let opts = GrepSearchOptions {
        mode: GrepMode::PlainText,
        ..Default::default()
    };
    for snap in restored_snapshots(&path) {
        for base in [false, true] {
            let blueprint = root.path().join("settings.blp");
            fs::write(&blueprint, "needle").unwrap();
            let mut p = unscanned(root.path());
            if base {
                p.import_base(snap.clone(), None).unwrap();
            } else {
                p.import_layer(snap.clone()).unwrap();
            }
            let changed = p.get_file_by_path(root.path().join("changed.rs")).unwrap();
            assert!(!changed.is_binary());
            assert!(
                p.get_file_by_path(root.path().join("still.png"))
                    .unwrap()
                    .is_binary()
            );
            let hits = |picker: &FilePicker| {
                let result = picker.grep(&query, &opts);
                let mut paths: Vec<_> = result
                    .files
                    .iter()
                    .map(|f| f.relative_path(picker))
                    .collect();
                paths.sort_unstable();
                paths
            };
            assert_eq!(
                hits(&p),
                ["changed.rs", "settings.blp"],
                "restored Blueprint"
            );
            fs::write(&blueprint, b"BLP2\0needle").unwrap();
            p.handle_create_or_modify(&blueprint).unwrap();
            assert_eq!(hits(&p), ["changed.rs"], "binary texture");
            fs::write(&blueprint, "edited needle").unwrap();
            p.handle_create_or_modify(&blueprint).unwrap();
            assert_eq!(hits(&p), ["changed.rs", "settings.blp"], "edited Blueprint");
        }
    }
}

#[test]
fn serialized_paths_exclude_deleted_and_skipped_records() {
    let root = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    let marker = "private-marker01";
    let gone = format!("{marker}.rs");
    let kept = "shared/found.rs";
    fs::create_dir(root.path().join("shared")).unwrap();
    for name in [gone.as_str(), kept] {
        fs::write(root.path().join(name), "hello").unwrap();
    }
    let mut p = picker(root.path());
    let saved = out.path().join("original.fff");
    p.save_layer(0, &saved).unwrap();
    let check = |snapshot: LayerSnapshot, expected: &[&str]| {
        let mut bytes = Vec::new();
        snapshot.write_to(&mut bytes).unwrap();
        assert!(!bytes.windows(marker.len()).any(|w| w == marker.as_bytes()));
        assert_eq!(
            bytes.windows(kept.len()).any(|w| w == kept.as_bytes()),
            expected.contains(&kept)
        );
        let loaded = LayerSnapshot::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.relative_paths().collect::<Vec<_>>(), expected);
    };
    for snap in restored_snapshots(&saved) {
        for base in [false, true] {
            let mut target = unscanned(root.path());
            let id = if base {
                target.import_base(snap.clone(), None).unwrap();
                0
            } else {
                target.import_layer(snap.clone()).unwrap()
            };
            assert!(target.remove_file_by_path(root.path().join(&gone)));
            check(target.export_layer(id).unwrap(), &[kept]);
            assert!(target.remove_file_by_path(root.path().join(kept)));
            check(target.export_layer(id).unwrap(), &[]);
        }
    }
    let id = p
        .import_layer(LayerSnapshot::load(&saved).unwrap())
        .unwrap();
    check(p.export_layer(id).unwrap(), &[]);
}

fn restored_snapshots(path: &std::path::Path) -> impl Iterator<Item = LayerSnapshot> {
    let copied = LayerSnapshot::load(path).unwrap();
    // SAFETY: both tests keep their private snapshot file immutable.
    let mapped =
        cfg!(target_endian = "little").then(|| unsafe { LayerSnapshot::map(path) }.unwrap());
    std::iter::once(copied).chain(mapped)
}
