use std::fs;

use fff_search::file_picker::FilePicker;
use fff_search::{
    FilePickerOptions, FuzzySearchOptions, IndexEntry, LayerBuilder, LayerSnapshot, PaginationArgs,
    QueryParser, SESSION_LAYER, SnapshotLayout,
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
    source
        .add_entries([IndexEntry::new("gone/file.txt")])
        .unwrap();
    source.remove_all_files_in_dir(root.path().join("gone"));
    let base = source.export_layer(0).unwrap();
    let overlay = source.export_layer(source.current_layer()).unwrap();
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

fn entries(paths: &[String]) -> Vec<IndexEntry<'_>> {
    paths
        .iter()
        .map(|p| IndexEntry::new(p).with_metadata(10, 1_700_000_000))
        .collect()
}

#[test]
fn add_entries_appends_to_the_open_layer_and_skips_duplicates() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    let added = picker
        .add_entries([
            IndexEntry::new("virtual/one.rs"),
            IndexEntry::new("virtual/two.rs"),
            IndexEntry::new("scanned.rs"),
            IndexEntry::new("virtual/one.rs"),
        ])
        .expect("add");
    assert_eq!(added, 2);

    // Explicit paths open their own layer instead of joining the session layer.
    let layer = picker.current_layer();
    assert_eq!(layer, SESSION_LAYER + 1);
    assert!(layer_paths(&picker, SESSION_LAYER).is_empty());
    assert_eq!(
        layer_paths(&picker, layer),
        vec!["virtual/one.rs", "virtual/two.rs"]
    );
    assert_eq!(picker.layers()[1].label, None);
    assert!(search_paths(&picker, "virtual").contains(&"virtual/two.rs".to_string()));
    assert!(search_dirs(&picker, "virtual").contains(&"virtual/".to_string()));

    // A second batch on the same open layer dedups against the first one.
    let added = picker
        .add_entries([
            IndexEntry::new("virtual/two.rs"),
            IndexEntry::new("virtual/three.rs"),
        ])
        .expect("add");
    assert_eq!(added, 1);
    assert_eq!(layer_paths(&picker, layer).len(), 3);
}

#[test]
fn add_entries_of_known_paths_opens_no_layer() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    assert_eq!(
        picker.add_entries([IndexEntry::new("scanned.rs")]).unwrap(),
        0
    );
    assert_eq!(picker.layers().len(), 1);
    assert_eq!(picker.current_layer(), SESSION_LAYER);
}

#[test]
fn add_entries_grows_past_the_overflow_reserve() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    let paths: Vec<String> = (0..5000)
        .map(|i| format!("gen/d{}/f{i}.rs", i % 37))
        .collect();
    let added = picker.add_entries(entries(&paths)).expect("add");
    assert_eq!(added, paths.len());
    assert_eq!(picker.live_file_count(), paths.len() + 1);

    let found = search_paths(&picker, "f4999");
    assert!(found.contains(&"gen/d4/f4999.rs".to_string()), "{found:?}");
    assert!(picker.get_file_by_path(base.join("gen/d0/f0.rs")).is_some());
}

#[test]
fn imported_layer_is_searchable_and_sealed_lookups_work() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut builder = LayerBuilder::new(Some("generated"));
    for i in 0..3000 {
        let path = format!("out/pkg{}/mod{i}.ts", i % 11);
        assert!(builder.push(&IndexEntry::new(&path).with_metadata(i, 0)));
    }
    assert!(!builder.push(&IndexEntry::new("/abs.rs")));
    let snapshot = builder.finish();
    assert_eq!(snapshot.layout(), SnapshotLayout::Sorted);
    assert_eq!(snapshot.file_count(), 3000);

    let mut picker = picker(base);
    let layer = picker.import_layer(snapshot).expect("import");
    assert_eq!(layer, SESSION_LAYER + 1);
    assert_eq!(layer_paths(&picker, layer).len(), 3000);
    assert_eq!(picker.layers()[1].label.as_deref(), Some("generated"));
    assert_eq!(
        picker.current_layer(),
        SESSION_LAYER,
        "an import does not open a layer for add_entries"
    );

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
    assert_eq!(layer_paths(&picker, layer).len(), 3000, "no duplicate row");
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
    assert_eq!(layer_paths(&picker, SESSION_LAYER), vec!["out/pkg0/new.ts"]);
    let open: Vec<bool> = picker.layers().iter().map(|l| l.is_open).collect();
    assert_eq!(open, [true, false]);
}

#[test]
fn add_entries_revives_a_tombstoned_file() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    assert_eq!(
        picker
            .add_entries([IndexEntry::new("virtual/gone.rs")
                .with_metadata(10, 30)
                .with_binary(true)])
            .expect("add"),
        1
    );
    let layer = picker.current_layer();
    assert!(picker.remove_file_by_path(base.join("virtual/gone.rs")));
    assert!(layer_paths(&picker, layer).is_empty());

    assert_eq!(
        picker
            .add_entries([IndexEntry::new("virtual/gone.rs")
                .with_metadata(5, 20)
                .with_binary(false)])
            .expect("add"),
        1
    );
    let revived = picker
        .get_file_by_path(base.join("virtual/gone.rs"))
        .unwrap();
    assert_eq!(
        (revived.size, revived.modified, revived.is_binary()),
        (5, 20, false)
    );
    assert_eq!(layer_paths(&picker, layer), vec!["virtual/gone.rs"]);
    assert_eq!(picker.files_in_layer(layer).len(), 1, "slot reused");
    assert!(search_paths(&picker, "gone").contains(&"virtual/gone.rs".to_string()));
}

#[test]
fn imported_entry_refreshes_tombstoned_base_metadata() {
    let tmp = TempDir::new().unwrap();
    let base = tmp.path();
    let path = base.join("before.rs");
    fs::write(&path, "original data").unwrap();
    let mut picker = picker(base);
    assert!(picker.remove_file_by_path(&path));
    let mut builder = LayerBuilder::new(None);
    assert!(
        builder.push(
            &IndexEntry::new("before.rs")
                .with_metadata(0, 1)
                .with_binary(true)
        )
    );
    picker.import_layer(builder.finish()).unwrap();
    let file = picker.get_file_by_path(path).unwrap();
    assert_eq!((file.size, file.modified, file.is_binary()), (0, 1, false));
    assert_eq!(
        picker.export_layer(0).unwrap().layout(),
        SnapshotLayout::Unsorted
    );
}

#[test]
fn grammar_survives_snapshot_import_and_a_rescan() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("base.ml"), "let base = 1").unwrap();
    let mut source = picker(root.path());
    let path = "lib/needle.ml";
    source.create_layer(Some("grammar")).expect("create layer");
    source.add_entries([IndexEntry::new(path)]).unwrap();
    let mut bytes = Vec::new();
    source
        .export_layer(source.current_layer())
        .unwrap()
        .write_to(&mut bytes)
        .unwrap();

    let mut target = picker(root.path());
    let base = target
        .get_file_by_path(root.path().join("base.ml"))
        .unwrap();
    assert!(!base.is_overflow());
    target.create_layer(None).expect("create layer");
    let id = target
        .import_layer(LayerSnapshot::from_bytes(&bytes).unwrap())
        .unwrap();
    assert_eq!(id, 3);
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
    picker
        .create_layer(Some("persisted"))
        .expect("create layer");
    let paths: Vec<String> = (0..500)
        .map(|i| format!("cache/{}/x{i}.js", i % 5))
        .collect();
    picker.add_entries(entries(&paths)).expect("add");
    let layer = picker.current_layer();

    let file = tmp.path().join("layer.fff");
    let written = picker.save_layer(layer, &file).expect("save");
    assert_eq!(written, fs::metadata(&file).expect("meta").len());

    let loaded = LayerSnapshot::load(&file).expect("load");
    assert_eq!(loaded.label(), Some("persisted"));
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
    assert_eq!(snapshot.layout(), SnapshotLayout::BasePartitioned);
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
fn explicit_layers_survive_a_rescan() {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path();
    fs::write(base.join("scanned.rs"), "scanned\n").expect("write");

    let mut picker = picker(base);
    picker
        .add_entries([IndexEntry::new("virtual/early.rs")])
        .expect("add");
    let early = picker.current_layer();
    let kept = picker.create_layer(Some("kept")).expect("create layer");
    picker
        .add_entries([
            IndexEntry::new("virtual/kept.rs"),
            IndexEntry::new("scanned.rs"),
        ])
        .expect("add");
    let watched = base.join("watched.rs");
    fs::write(&watched, "watched\n").expect("write");
    picker.handle_create_or_modify(&watched).expect("watch");
    fs::write(base.join("added_on_disk.rs"), "new\n").expect("write");

    let shape = |picker: &FilePicker| -> Vec<(u8, Option<String>, bool)> {
        picker
            .layers()
            .iter()
            .map(|l| (l.id, l.label.clone(), l.is_open))
            .collect()
    };
    let before = shape(&picker);
    picker.collect_files().expect("rescan");

    // Ids, labels and the open layer are unchanged.
    assert_eq!(shape(&picker), before);
    assert_eq!(layer_paths(&picker, early), vec!["virtual/early.rs"]);
    assert_eq!(layer_paths(&picker, kept), vec!["virtual/kept.rs"]);
    assert_eq!(picker.current_layer(), kept);
    picker
        .add_entries([IndexEntry::new("virtual/after.rs")])
        .expect("add");
    assert_eq!(
        layer_paths(&picker, kept),
        vec!["virtual/kept.rs", "virtual/after.rs"]
    );

    let paths = live_paths(&picker);
    for expected in ["added_on_disk.rs", "watched.rs", "virtual/early.rs"] {
        assert!(paths.contains(&expected.to_string()), "{expected}");
    }
    assert_eq!(
        paths.iter().filter(|p| p.as_str() == "scanned.rs").count(),
        1
    );
    // The session layer is rebuilt from disk, not carried over.
    assert!(layer_paths(&picker, SESSION_LAYER).is_empty());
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
fn a_rescan_applies_worktree_git_status_to_the_live_overlay() {
    let tmp = TempDir::new().unwrap();
    let repo = git2::Repository::init(tmp.path()).unwrap();
    let mut picker = picker(tmp.path());
    let layer = picker.create_layer(None).unwrap();
    picker.add_entries([IndexEntry::new("tracked.rs")]).unwrap();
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
    let row = &picker.files_in_layer(layer)[0];
    assert!(!row.is_deleted());
    assert!(
        row.git_status
            .unwrap()
            .contains(fff_search::git::Status::WT_MODIFIED)
    );
}

#[test]
fn an_explicit_path_stays_in_its_layer_when_a_rescan_finds_it_on_disk() {
    let tmp = TempDir::new().unwrap();
    let out = TempDir::new().unwrap();
    fs::write(tmp.path().join("scanned.rs"), "").unwrap();
    let mut picker = picker(tmp.path());
    let layer = picker.create_layer(Some("generated")).unwrap();
    picker
        .add_entries([IndexEntry::new("generated.rs")])
        .unwrap();

    fs::write(tmp.path().join("generated.rs"), "fn main() {}").unwrap();
    picker.collect_files().unwrap();
    assert_eq!(layer_paths(&picker, layer), ["generated.rs"]);
    assert_eq!(picker.files_in_layer(layer)[0].size, 12);
    assert_eq!(search_paths(&picker, "generated"), ["generated.rs"]);
    let saved = out.path().join("generated.fff");
    picker.save_layer(layer, &saved).unwrap();
    assert_eq!(LayerSnapshot::load(&saved).unwrap().file_count(), 1);

    fs::remove_file(tmp.path().join("generated.rs")).unwrap();
    picker.collect_files().unwrap();
    assert_eq!(layer_paths(&picker, layer), ["generated.rs"]);
    assert_eq!(search_paths(&picker, "generated"), ["generated.rs"]);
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
    let layer = picker.create_layer(None).unwrap();
    let paths: Vec<String> = (0..50).map(|i| format!("dir{i}/virtual.rs")).collect();
    picker.add_entries(entries(&paths)).unwrap();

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
    let mut builder = LayerBuilder::new(None);
    for name in ["changed.rs", "still.png", "actual.rs"] {
        assert!(builder.push(&IndexEntry::new(name).with_metadata(7, 1).with_binary(true)));
    }
    builder.finish().save(&path).unwrap();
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
            let result = p.grep(&query, &opts);
            assert_eq!(result.matches.len(), 1);
            assert_eq!(
                result.files[result.matches[0].file_index].relative_path(&p),
                "changed.rs"
            );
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
