use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use fff_search::file_picker::{FilePicker, FilePickerOptions};
use fff_search::{FuzzySearchOptions, LayerSnapshot, PaginationArgs, QueryParser};

fn scanned_picker(dir: &std::path::Path) -> FilePicker {
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: dir.to_str().unwrap().into(),
        watch: false,
        enable_home_dir_scanning: true,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    picker
}

fn search(picker: &FilePicker, query: &str) -> usize {
    let parser = QueryParser::default();
    let parsed = parser.parse(query);
    picker
        .fuzzy_search(
            &parsed,
            None,
            FuzzySearchOptions {
                max_threads: 0,
                pagination: PaginationArgs {
                    offset: 0,
                    limit: 50,
                },
                ..Default::default()
            },
        )
        .total_matched
}

fn bench_snapshot(c: &mut Criterion) {
    let repo = std::env::var_os("FFF_BENCH_REPO")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap());
    let as_base = scanned_picker(&repo);
    let snap = as_base.export_layer(0).unwrap();
    let count = snap.file_count();
    let Some(probe) = snap.relative_paths().nth(count / 2) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("layer.fff");
    let bytes = snap.save(&file).unwrap();
    eprintln!(
        "layer file: {count} files, {} dirs, {bytes} bytes ({:.1} B/file), arena {} bytes",
        snap.dir_count(),
        bytes as f64 / count as f64,
        snap.arena_bytes()
    );

    let mut group = c.benchmark_group("layer_persist");
    group.throughput(Throughput::Elements(count as u64));
    group.sample_size(20);
    group.bench_function("save", |b| b.iter(|| snap.save(&file).unwrap()));
    group.bench_function("load", |b| {
        b.iter(|| black_box(LayerSnapshot::load(&file).unwrap()))
    });

    if cfg!(target_endian = "little") {
        group.bench_function("map", |b| {
            // SAFETY: this benchmark owns the snapshot and only replaces it between iterations.
            b.iter(|| black_box(unsafe { LayerSnapshot::map(&file) }.unwrap()))
        });
        group.bench_function("map_unchecked", |b| {
            // SAFETY: this benchmark just saved the snapshot and no other writer has access.
            b.iter(|| black_box(unsafe { LayerSnapshot::map_unchecked(&file) }.unwrap()))
        });
    }

    let target = tempfile::tempdir().unwrap();
    let mut picker = scanned_picker(target.path());
    let layer = picker
        .import_layer(LayerSnapshot::load(&file).unwrap())
        .unwrap();
    group.bench_function("export_layer", |b| {
        b.iter(|| black_box(picker.export_layer(layer).unwrap()))
    });
    group.bench_function("load_import_base", |b| {
        b.iter_batched(
            || {
                (
                    scanned_picker(target.path()),
                    LayerSnapshot::load(&file).unwrap(),
                )
            },
            |(mut picker, snap)| {
                picker.import_base(snap, None).unwrap();
                picker
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
    let as_layer = picker;
    let mut group = c.benchmark_group("layer_search");
    group.sample_size(30);
    for query in ["handler", "pkg7 service", "idx99"] {
        group.bench_function(format!("base/{query}"), |b| {
            b.iter(|| black_box(search(&as_base, query)))
        });
        group.bench_function(format!("sealed_layer/{query}"), |b| {
            b.iter(|| black_box(search(&as_layer, query)))
        });
    }

    // Path lookup: watcher hits resolve a relative path to an index slot.
    let base_probe = repo.join(&probe);
    let probe = target.path().join(&probe);
    group.bench_function("lookup_path/base", |b| {
        b.iter(|| black_box(as_base.get_file_by_path(&base_probe).is_some()))
    });
    group.bench_function("lookup_path/sealed_layer", |b| {
        b.iter(|| black_box(as_layer.get_file_by_path(&probe).is_some()))
    });
    group.finish();
}

// Real repo: fresh filesystem scan vs restoring the saved base. Set
// FFF_BENCH_REPO to enable.
fn bench_real_repo(c: &mut Criterion) {
    let Ok(repo) = std::env::var("FFF_BENCH_REPO") else {
        return;
    };
    let repo = std::path::PathBuf::from(repo);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("base.fff");

    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: repo.to_str().unwrap().into(),
        watch: false,
        ..Default::default()
    })
    .unwrap();
    let started = Instant::now();
    picker.collect_files().unwrap();
    let scan = started.elapsed();
    let files = picker.get_files().len();
    let bytes = picker.save_layer(0, &file).unwrap();
    eprintln!(
        "{}: {files} files, first scan {scan:?}, base file {bytes} bytes",
        repo.display()
    );

    let mut group = c.benchmark_group("real_repo");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(20));
    group.bench_function("fresh_scan", |b| {
        b.iter_batched(
            || {
                FilePicker::new(FilePickerOptions {
                    base_path: repo.to_str().unwrap().into(),
                    watch: false,
                    ..Default::default()
                })
                .unwrap()
            },
            |mut picker| {
                picker.collect_files().unwrap();
                picker
            },
            BatchSize::PerIteration,
        )
    });
    group.bench_function("load_base_from_file", |b| {
        b.iter_batched(
            || {
                FilePicker::new(FilePickerOptions {
                    base_path: repo.to_str().unwrap().into(),
                    watch: false,
                    ..Default::default()
                })
                .unwrap()
            },
            |mut picker| {
                picker
                    .import_base(LayerSnapshot::load(&file).unwrap(), None)
                    .unwrap();
                picker
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
}

criterion_group!(benches, bench_snapshot, bench_real_repo);
criterion_main!(benches);
