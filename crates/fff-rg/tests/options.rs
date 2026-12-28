use std::fs;
use std::path::Path;
use std::process::{Command, Output};

#[test]
fn a_single_exact_hit_suppresses_fuzzy_matches_across_all_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.rs"), "fn schema_index() {}\nschema_index();\n").unwrap();
    fs::write(root.join("b.rs"), "fn shcema_index() {}\n").unwrap();
    let args = ["--fff-fuzzy-fallback", "-I", "-o", "shcema_index", "."];
    assert_eq!(run(root, &args).stdout, b"shcema_index\n");
    fs::remove_file(root.join("b.rs")).unwrap();
    assert_eq!(run(root, &["shcema_index", "."]).status.code(), Some(1));
    assert_eq!(run(root, &args).stdout, b"schema_index\nschema_index\n");
    let both = run(
        root,
        &[
            "--fff-definitions",
            "--fff-fuzzy-fallback",
            "--column",
            "-o",
            "shcema_index",
            "a.rs",
        ],
    );
    assert!(both.status.success());
    assert_eq!(both.stdout, b"1:4:schema_index\n");
}

#[test]
fn definitions_use_the_match_span_and_filename() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let text = "fn relay() { schema_index(); }\npub fn schema_index() {}\nschema_index();\n";
    fs::write(root.join("file.rs"), text).unwrap();
    fs::write(root.join("unknown.txt"), text).unwrap();
    let hits = run(root, &["-Iino", "--fff-definitions", "SCHEMA_[a-z]+", "."]);
    assert!(hits.status.success());
    assert_eq!(hits.stdout, b"2:schema_index\n");
    let json = run(
        root,
        &["--json", "--fff-definitions", "schema_index", "file.rs"],
    );
    assert!(json.status.success());
    let records: Vec<serde_json::Value> = json
        .stdout
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty())
        .map(|s| serde_json::from_slice(s).unwrap())
        .collect();
    assert_eq!(records[1]["data"]["submatches"][0]["start"], 7);
    assert_eq!(records[1]["data"]["line_number"], 2);
}

#[test]
fn extension_names_stay_literal_in_option_values_and_after_double_dash() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("--fff-serve"), "--fff-definitions\n").unwrap();
    for args in [
        &["-e", "--fff-definitions", "--", "--fff-serve"][..],
        &["--", "--fff-definitions", "--fff-serve"],
        &["--fff-no-index", "-e--fff-definitions", "--", "--fff-serve"],
    ] {
        let result = run(root, args);
        assert!(result.status.success());
        assert_eq!(result.stdout, b"--fff-definitions\n");
    }
}

#[test]
fn fuzzy_fallback_does_not_mask_errors_or_replay_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("file.rs"), "fn schema_index() {}\n").unwrap();
    for args in [
        &["--fff-fuzzy-fallback", "[", "."][..],
        &["--fff-fuzzy-fallback", "--json", "shcema_index", "."],
        &["--fff-fuzzy-fallback", "shcema_index", ".", "missing"],
        &["--fff-fuzzy-fallback", "shcema_index", "-"],
        &["--fff-definitions", "--multiline", "schema_index", "."],
    ] {
        let result = run(root, args);
        assert_eq!(result.status.code(), Some(2), "{args:?}");
        assert!(result.stdout.is_empty(), "{args:?}");
    }
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fff-rg"))
        .current_dir(root)
        .args(args)
        .env_remove("RIPGREP_CONFIG_PATH")
        .env("FFF_RG_NO_INDEX", "1")
        .output()
        .unwrap()
}
