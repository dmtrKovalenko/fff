use criterion::{BenchmarkId, Criterion, black_box, criterion_group, criterion_main};
use fff::file_picker::{FFFMode, FilePicker};
use fff::types::PaginationArgs;
use fff::{FilePickerOptions, FuzzySearchOptions, GrepMode, GrepSearchOptions, QueryParser};
use std::path::PathBuf;

fn bench_picker(c: &mut Criterion) {
    let path = match std::env::var_os("FFF_BENCH_PATH") {
        Some(path) => PathBuf::from(path),
        None if std::path::Path::new("big-repo").is_dir() => PathBuf::from("big-repo"),
        None => {
            eprintln!("Set FFF_BENCH_PATH or provide ./big-repo to run the Neovim benchmarks");
            return;
        }
    };
    let root = fff::path_utils::canonicalize(&path).expect("benchmark repository must exist");
    assert!(root.is_dir(), "benchmark repository must be a directory");
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: root.to_str().expect("UTF-8 repository path").to_owned(),
        mode: FFFMode::Neovim,
        watch: false,
        ..Default::default()
    })
    .unwrap();
    picker.collect_files().unwrap();
    let count = picker.live_file_count();
    assert!(count > 0, "benchmark repository must contain files");
    eprintln!("Indexed {count} files");

    bench_search_queries(c, &picker);
    bench_search_thread_scaling(c, &picker);
    bench_search_result_limits(c, &picker);
    bench_search_scalability(c, &picker);
    bench_search_ordering(c, &picker);
    bench_pagination_performance(c, &picker);
    bench_grep_search(c, &picker);
}

fn bench_search_queries(c: &mut Criterion, picker: &FilePicker) {
    let mut group = c.benchmark_group("search");
    group.sample_size(100);

    let test_queries = vec![
        ("short", "mod"),
        ("medium", "controller"),
        ("long", "user_authentication"),
        ("typo", "contrlr"),
        ("partial", "src/lib"),
    ];

    let parser = QueryParser::default();

    for (name, query) in test_queries {
        let parsed = parser.parse(query);
        group.bench_with_input(BenchmarkId::new("query", name), &query, |b, &_query| {
            b.iter(|| {
                let results = picker.fuzzy_search(
                    black_box(&parsed),
                    None,
                    FuzzySearchOptions {
                        max_threads: 4,
                        current_file: None,
                        project_path: None,

                        combo_boost_score_multiplier: 100,
                        min_combo_count: 3,
                        pagination: PaginationArgs {
                            offset: 0,
                            limit: 100,
                        },
                    },
                );
                results.total_matched
            });
        });
    }

    group.finish();
}

fn bench_search_thread_scaling(c: &mut Criterion, picker: &FilePicker) {
    let mut group = c.benchmark_group("thread_scaling");
    group.sample_size(100);

    let query = "controller";
    let parser = QueryParser::default();
    let parsed = parser.parse(query);
    let thread_counts = vec![1, 2, 4, 8];

    for threads in thread_counts {
        group.bench_with_input(
            BenchmarkId::from_parameter(threads),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    let results = picker.fuzzy_search(
                        black_box(&parsed),
                        None,
                        FuzzySearchOptions {
                            max_threads: threads,
                            current_file: None,
                            project_path: None,

                            combo_boost_score_multiplier: 100,
                            min_combo_count: 3,
                            pagination: PaginationArgs {
                                offset: 0,
                                limit: 100,
                            },
                        },
                    );
                    results.total_matched
                });
            },
        );
    }

    group.finish();
}

fn bench_search_result_limits(c: &mut Criterion, picker: &FilePicker) {
    let mut group = c.benchmark_group("result_limits");
    group.sample_size(100);

    let query = "mod";
    let parser = QueryParser::default();
    let parsed = parser.parse(query);
    let result_limits = vec![10, 50, 100, 500];

    for limit in result_limits {
        group.bench_with_input(BenchmarkId::from_parameter(limit), &limit, |b, &limit| {
            b.iter(|| {
                let results = picker.fuzzy_search(
                    black_box(&parsed),
                    None,
                    FuzzySearchOptions {
                        max_threads: 4,
                        current_file: None,
                        project_path: None,

                        combo_boost_score_multiplier: 100,
                        min_combo_count: 3,
                        pagination: PaginationArgs { offset: 0, limit },
                    },
                );
                results.total_matched
            });
        });
    }

    group.finish();
}

fn bench_search_scalability(c: &mut Criterion, picker: &FilePicker) {
    if picker.get_files().len() < 1000 {
        eprintln!(
            "Skipping scalability benchmark: need at least 1000 files, got {}",
            picker.get_files().len()
        );
        return;
    }

    let mut group = c.benchmark_group("search_scalability");
    group.sample_size(50);

    let parser = QueryParser::default();
    let selectivity_queries = vec![
        ("broad_a", "a"),
        ("medium_mod", "mod"),
        ("narrow_controller", "controller"),
        ("very_narrow_user_auth", "user_authentication"),
    ];

    for (name, query) in selectivity_queries {
        let parsed = parser.parse(query);
        group.bench_with_input(BenchmarkId::from_parameter(name), &name, |b, _| {
            b.iter(|| {
                let results = picker.fuzzy_search(
                    black_box(&parsed),
                    None,
                    FuzzySearchOptions {
                        max_threads: 4,
                        current_file: None,
                        project_path: None,

                        combo_boost_score_multiplier: 100,
                        min_combo_count: 3,
                        pagination: PaginationArgs {
                            offset: 0,
                            limit: 100,
                        },
                    },
                );
                results.total_matched
            });
        });
    }

    group.finish();
}

fn bench_search_ordering(c: &mut Criterion, picker: &FilePicker) {
    let mut group = c.benchmark_group("ordering");
    group.sample_size(100);

    let parser = QueryParser::default();
    let parsed_controller = parser.parse("controller");
    let parsed_mod = parser.parse("mod");

    // Benchmark normal order (descending)
    group.bench_function("normal_order", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed_controller),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 0,
                        limit: 100,
                    },
                },
            );
            results.total_matched
        });
    });

    // Benchmark reverse order (ascending)
    group.bench_function("reverse_order", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed_controller),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 0,
                        limit: 100,
                    },
                },
            );
            results.total_matched
        });
    });

    // Benchmark with large result set
    group.bench_function("normal_order_large", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed_mod),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 0,
                        limit: 500,
                    },
                },
            );
            results.total_matched
        });
    });

    group.bench_function("reverse_order_large", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed_mod),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 0,
                        limit: 500,
                    },
                },
            );
            results.total_matched
        });
    });

    // Benchmark with small result set
    group.bench_function("normal_order_small", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed_controller),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 0,
                        limit: 10,
                    },
                },
            );
            results.total_matched
        });
    });

    group.bench_function("reverse_order_small", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed_controller),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 0,
                        limit: 10,
                    },
                },
            );
            results.total_matched
        });
    });

    group.finish();
}

fn bench_pagination_performance(c: &mut Criterion, picker: &FilePicker) {
    let mut group = c.benchmark_group("pagination");
    group.sample_size(100);

    let query = "mod";
    let parser = QueryParser::default();
    let parsed = parser.parse(query);
    let page_size = 40;

    // Benchmark first page (uses partial sort optimization)
    group.bench_function("page_0_size_40", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 0,
                        limit: page_size,
                    },
                },
            );
            results.total_matched
        });
    });

    // Benchmark 10th page (requires full sort, no optimization)
    group.bench_function("page_10_size_40", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 10,
                        limit: page_size,
                    },
                },
            );
            results.total_matched
        });
    });

    // Benchmark 50th page (even deeper pagination)
    group.bench_function("page_50_size_40", |b| {
        b.iter(|| {
            let results = picker.fuzzy_search(
                black_box(&parsed),
                None,
                FuzzySearchOptions {
                    max_threads: 4,
                    current_file: None,
                    project_path: None,

                    combo_boost_score_multiplier: 100,
                    min_combo_count: 3,
                    pagination: PaginationArgs {
                        offset: 50,
                        limit: page_size,
                    },
                },
            );
            results.total_matched
        });
    });

    group.finish();
}

fn bench_grep_search(c: &mut Criterion, picker: &FilePicker) {
    let mut group = c.benchmark_group("grep");
    group.sample_size(50);

    let options = GrepSearchOptions {
        max_file_size: 10 * 1024 * 1024,
        max_matches_per_file: 0,
        smart_case: true,
        casing: None,
        file_offset: 0,
        page_limit: 100,
        mode: GrepMode::PlainText,
        time_budget_ms: 0,
        enforce_time_budget: false,
        before_context: 0,
        after_context: 0,
        classify_definitions: Default::default(),
        trim_whitespace: false,
        abort_signal: None,
    };

    let test_queries = vec![
        ("common", "struct"),
        ("specific", "DEFINE_MUTEX"),
        ("path_filter", "*.h mutex"),
    ];

    let grep_parser = fff::QueryParser::new(fff::GrepConfig);

    for (name, query) in &test_queries {
        let parsed = grep_parser.parse(query);

        group.bench_with_input(BenchmarkId::new("grep", name), query, |b, _| {
            b.iter(|| {
                let result = picker.grep(black_box(&parsed), black_box(&options));
                result.matches.len()
            });
        });
    }

    group.finish();
}

criterion_group!(benches, bench_picker);
criterion_main!(benches);
