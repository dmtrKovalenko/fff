#![cfg(unix)]

use proptest::test_runner::{Config, TestRunner};
use rustix::process::{Pid, Signal, kill_process};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_fff-rg");

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = kill_process(Pid::from_child(&self.0), Signal::TERM);
        let _ = self.0.wait();
    }
}

struct Repo {
    dir: TempDir,
    root: PathBuf,
    sockets: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/hit.rs"), "fn needle() {}\nneedle();\n").unwrap();
        fs::write(root.join("src/miss.rs"), "fn staleX() {}\n").unwrap();
        let sockets = dir.path().join("s");
        Self { dir, root, sockets }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.root)
            .env("FFF_RG_DIR", &self.sockets)
            .env_remove("RIPGREP_CONFIG_PATH")
            .env_remove("FFF_RG")
            .env_remove("FFF_RG_SOCKET")
            .env_remove("FFF_RG_NO_INDEX");
        cmd
    }

    fn start(&self) -> Host {
        let mut host = Host(
            self.command()
                .arg("--fff-serve")
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut reader = BufReader::new(host.0.stderr.take().unwrap());
        let mut ready = String::new();
        reader.read_line(&mut ready).unwrap();
        assert!(ready.starts_with("Sharing "), "{ready}");
        host
    }

    fn compare(&self, args: &[&str]) -> Output {
        let cold = self
            .command()
            .args(args)
            .env("FFF_RG_NO_INDEX", "1")
            .output()
            .unwrap();
        let live = self.command().args(args).output().unwrap();
        assert_eq!(live.status, cold.status, "{args:?}");
        assert_eq!(live.stdout, cold.stdout, "{args:?}");
        assert_eq!(live.stderr, cold.stderr, "{args:?}");
        live
    }

    fn trace(&self, base: &Path) -> String {
        let trace = self
            .command()
            .current_dir(base)
            .args(["--trace", "needle", "."])
            .output()
            .unwrap();
        String::from_utf8_lossy(&trace.stderr).into_owned()
    }
}

#[test]
fn standalone_needs_neither_rg_nor_a_writable_socket_directory() {
    let repo = Repo::new();
    let output = repo
        .command()
        .env("PATH", "")
        .args(["-l", "needle", "src"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"src/hit.rs\n");
    assert!(!repo.sockets.exists());
    assert_eq!(repo.compare(&["notHere", "."]).status.code(), Some(1));
    assert_eq!(repo.compare(&["[", "."]).status.code(), Some(2));
}

#[test]
fn live_index_skips_misses_but_never_owns_the_file_list() {
    let repo = Repo::new();
    let sub = repo.root.join("src");
    let _host = repo.start();
    assert!(repo.trace(&sub).contains("FFF index skipped ./miss.rs"));
    assert!(
        !repo
            .trace(repo.dir.path())
            .contains("using a live FFF index")
    );

    let path = sub.join("miss.rs");
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, "fn needle() {}\n").unwrap();
    fs::File::open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::write(sub.join("new.rs"), "needle\n").unwrap();
    fs::write(sub.join(".rgignore"), "hit.rs\n").unwrap();
    assert_eq!(
        repo.compare(&["--sort=path", "-l", "needle", "src"]).stdout,
        b"src/miss.rs\nsrc/new.rs\n"
    );
    fs::rename(sub.join("new.rs"), sub.join("hit.rs")).unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(
        repo.compare(&["-l", "needle", "src"]).status.code(),
        Some(1)
    );
    assert_eq!(
        repo.compare(&["-l", "needle", "src/hit.rs"]).stdout,
        b"src/hit.rs\n"
    );
}

#[test]
fn output_and_status_match_an_unfiltered_walk() {
    let repo = Repo::new();
    let files: &[(&str, &[u8])] = &[
        ("empty", b""),
        ("two lines", b"start\r\nneedle needle\r\nfinal"),
        ("--needle", b"NEEDLE"),
        ("unicode", "ſkKip  ſKip\n".as_bytes()),
        ("binary", b"needle\0\xff\n"),
        ("invalid", b"\xffneedle\xfe\n"),
        ("utf16", b"\xff\xfen\0e\0e\0d\0l\0e\0"),
        ("hidden", b"needle\n"),
        (".secret", b"needle\n"),
        (".rgignore", b"hidden\n"),
        ("photo.jpg", b"needle\n"),
    ];
    for (path, data) in files {
        fs::write(repo.root.join(path), data).unwrap();
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let non_utf8 = std::ffi::OsStr::from_bytes(b"bad-\xff");
        fs::write(repo.root.join(non_utf8), b"needle").unwrap();
    }
    symlink("src/hit.rs", repo.root.join("link")).unwrap();
    fs::create_dir(repo.root.join("node_modules")).unwrap();
    fs::write(repo.root.join("node_modules/a"), "needle").unwrap();
    let mut large = fs::File::create(repo.root.join("large")).unwrap();
    large.write_all(&vec![b'x'; 2 * 1024 * 1024]).unwrap();
    large.write_all(b"\nneedle\n").unwrap();
    let _host = repo.start();
    assert!(repo.trace(&repo.root).contains("FFF index skipped"));
    for args in [
        &["--files", "--null"][..],
        &["-i", "skip"],
        &["-i", r"\bskip\b"],
        &["-i", r"(?u:skip)", "--no-unicode"],
        &[r"(?:needle)?(start|final)"],
        &[r"^fn (needle)+\("],
        &["-U", r"start\r?\nneedle"],
        &["--files-without-match", "needle"],
        &["-c", "--include-zero", "needle"],
        &["-g", "*.rs", "needle"],
        &["-L", "-uu", "-n", "needle"],
        &["-e", "needle", "-e", "start"],
        &["--files", "src/hit.rs", "src"],
        &["-l", "--", "--needle"],
        &["--max-filesize", "1K", "-v", "needle"],
        &["-E", "utf-16le", "needle", "utf16"],
        &["-l", "needle", "wrong", "src"],
        &["--unknown-flag"],
        &["--pcre2", "needle(?= )"],
    ] {
        let mut argv = vec!["--sort=path"];
        argv.extend_from_slice(args);
        repo.compare(&argv);
    }

    let config = repo.dir.path().join("config");
    fs::write(&config, "-i\n--files-with-matches\n--glob=*.rs\n").unwrap();
    let output = repo
        .command()
        .env("RIPGREP_CONFIG_PATH", config)
        .args(["NEEDLE", "."])
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"./src/hit.rs\n");
}

#[test]
fn hosts_coexist_and_a_dead_or_incompatible_host_falls_back() {
    let repo = Repo::new();
    let first = repo.start();
    let path = fs::read_dir(&repo.sockets)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let second = repo.start();
    drop(first);
    assert!(!path.exists());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| assert!(repo.trace(&repo.root).contains("FFF index skipped")));
        }
    });
    let active = fs::read_dir(&repo.sockets)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for message in [b"FRG9\x02hi".as_slice(), b"FRG1\xff", b"FRG1\x08a"] {
        let mut stream = UnixStream::connect(&active).unwrap();
        stream.write_all(message).unwrap();
    }
    assert!(repo.trace(&repo.root).contains("FFF index skipped"));
    drop(second);
    assert_eq!(fs::read_dir(&repo.sockets).unwrap().count(), 0);

    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let invalid = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"bad version").unwrap();
    });
    repo.compare(&["--sort=path", "needle", "."]);
    invalid.join().unwrap();
    repo.compare(&["--sort=path", "needle", "."]);
}

#[test]
fn a_harness_can_pin_one_picker_and_bypass_it_per_command() {
    let repo = Repo::new();
    let selected = repo.start();
    let socket = fs::read_dir(&repo.sockets)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let _other = repo.start();
    let mut cmd = repo.command();
    cmd.args(["--trace", "-l", "needle", "src"])
        .env("FFF_RG_SOCKET", &socket)
        .env("FFF_RG_DIR", repo.dir.path().join("missing"));

    let live = cmd.output().unwrap();
    assert_eq!(live.stdout, b"src/hit.rs\n");
    assert!(String::from_utf8_lossy(&live.stderr).contains("FFF index skipped src/miss.rs"));

    let outside = repo
        .command()
        .env("FFF_RG_SOCKET", &socket)
        .args(["--trace", "-l", "needle", ".."])
        .output()
        .unwrap();
    assert!(outside.status.success());
    assert!(!String::from_utf8_lossy(&outside.stderr).contains("using a live FFF index"));

    fs::set_permissions(&repo.sockets, fs::Permissions::from_mode(0o755)).unwrap();
    let insecure = cmd.output().unwrap();
    assert_eq!(insecure.stdout, live.stdout);
    assert!(!String::from_utf8_lossy(&insecure.stderr).contains("using a live FFF index"));
    fs::set_permissions(&repo.sockets, fs::Permissions::from_mode(0o700)).unwrap();

    cmd.env("FFF_RG_DIR", &repo.sockets);
    for (key, value) in [("FFF_RG", "0"), ("FFF_RG_NO_INDEX", "1")] {
        let plain = cmd.env(key, value).output().unwrap();
        assert_eq!(plain.stdout, live.stdout);
        assert!(!String::from_utf8_lossy(&plain.stderr).contains("using a live FFF index"));
        cmd.env_remove(key);
    }

    drop(selected);
    assert!(repo.trace(&repo.root).contains("using a live FFF index"));
    for path in [socket.as_path(), Path::new(""), Path::new("relative.sock")] {
        let stale = cmd.env("FFF_RG_SOCKET", path).output().unwrap();
        assert_eq!(stale.status, live.status);
        assert_eq!(stale.stdout, live.stdout);
        assert!(!String::from_utf8_lossy(&stale.stderr).contains("using a live FFF index"));
    }
}

#[test]
fn private_sockets_are_required() {
    let repo = Repo::new();
    fs::create_dir(&repo.sockets).unwrap();
    fs::set_permissions(&repo.sockets, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        repo.command()
            .arg("--fff-serve")
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert_eq!(fs::read_dir(&repo.sockets).unwrap().count(), 0);
    assert!(repo.compare(&["needle", "."]).status.success());
}

#[test]
fn an_unreadable_file_prevents_a_fuzzy_retry() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let repo = Repo::new();
    let _host = repo.start();
    let miss = repo.root.join("src/miss.rs");
    fs::set_permissions(&miss, fs::Permissions::from_mode(0o000)).unwrap();
    let exact = repo.compare(&["--sort=path", "needle", "."]);
    let fuzzy = repo.compare(&["--fff-fuzzy-fallback", "needel", "."]);
    assert_eq!(exact.status.code(), Some(2));
    assert_eq!(fuzzy.status.code(), Some(2));
    assert!(fuzzy.stdout.is_empty());
    assert!(!fuzzy.stderr.is_empty());
}

#[test]
fn only_a_required_literal_can_prune_the_exact_pass() {
    let repo = Repo::new();
    let _host = repo.start();
    let query = [r"\b(needle)\b", "src"];
    let live = repo.command().arg("--trace").args(query).output().unwrap();
    assert!(String::from_utf8_lossy(&live.stderr).contains("FFF index skipped src/miss.rs"));
    let cold = repo
        .command()
        .args(["--trace", "--fff-no-index"])
        .args(query)
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&cold.stderr).contains("using a live FFF index"));
    assert_eq!(live.stdout, cold.stdout);
    assert_eq!(
        repo.compare(&["-I", "--fff-definitions", "needle", "."])
            .stdout,
        b"fn needle() {}\n"
    );
    let fuzzy = repo.compare(&[
        "-I",
        "--fff-fuzzy-fallback",
        "--fff-definitions",
        "needel",
        ".",
    ]);
    assert_eq!(fuzzy.stdout, b"fn needle() {}\n");
}

#[test]
fn replacing_a_pickers_base_from_a_snapshot_replaces_the_shared_index() {
    use fff_search::{FilePicker, FilePickerOptions, SharedFilePicker, SharedFrecency};
    let mut repo = Repo::new();
    let shared = SharedFilePicker::with_rg_index();
    let frecency = SharedFrecency::default();
    FilePicker::new_with_shared_state(
        shared.clone(),
        frecency.clone(),
        FilePickerOptions {
            base_path: repo.root.to_str().unwrap().into(),
            enable_content_indexing: true,
            watch: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(shared.wait_for_indexing_complete(Duration::from_secs(5)));
    let snapshot = {
        let guard = shared.read().unwrap();
        guard.as_ref().unwrap().export_layer(0).unwrap()
    };
    let old = shared.rg_socket().unwrap();
    {
        let _guard = shared.write().unwrap();
        assert!(shared.rg_socket().is_none());
    }
    let mut pinned = shared.rg_command(BIN);
    pinned
        .current_dir(&repo.root)
        .env_remove("FFF_RG")
        .env_remove("FFF_RG_NO_INDEX")
        .args(["--no-config", "--trace", "-l", "needle", "src"]);
    let before = pinned.output().unwrap();
    assert!(String::from_utf8_lossy(&before.stderr).contains("FFF index skipped src/miss.rs"));
    repo.sockets = old.parent().unwrap().to_owned();
    assert!(
        repo.trace(&repo.root)
            .contains("FFF index skipped ./src/miss.rs")
    );
    fs::write(repo.root.join("src/hit.rs"), "fn unused() {}\n").unwrap();
    fs::write(repo.root.join("src/miss.rs"), "fn needle() {}\n").unwrap();
    shared.import_base(snapshot, &frecency).unwrap();
    assert!(shared.wait_for_indexing_complete(Duration::from_secs(5)));
    assert!(!old.exists());
    let after = pinned.output().unwrap();
    assert_eq!(after.stdout, b"src/miss.rs\n");
    assert!(!String::from_utf8_lossy(&after.stderr).contains("using a live FFF index"));
    assert_ne!(shared.rg_socket().unwrap(), old);
    assert!(
        repo.trace(&repo.root)
            .contains("FFF index skipped ./src/hit.rs")
    );
    assert_eq!(
        repo.compare(&["-l", "needle", "src"]).stdout,
        b"src/miss.rs\n"
    );
    shared.cancel();
    shared.write().unwrap().take();
    assert!(!repo.trace(&repo.root).contains("using a live FFF index"));
}

#[test]
fn generated_searches_on_real_sources_match_the_upstream_driver() {
    let mut repo = Repo::new();
    repo.root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fff-core/src");
    let _host = repo.start();
    let queries = [
        "BigramFilter",
        "fn ",
        "a|b",
        "shared_picker",
        "read_for_index",
        "noSuchIdentifier",
    ];
    let flags = [
        "-F",
        "-i",
        "-s",
        "-S",
        "-w",
        "-l",
        "-c",
        "-n",
        "-C1",
        "--column",
        "--heading",
        "-o",
        "-H",
        "--color=always",
        "--trim",
    ];
    let cases = (
        0..queries.len(),
        proptest::collection::vec(0..flags.len(), 0..6),
    );
    TestRunner::new(Config {
        cases: 32,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&cases, |(q, choices)| {
        let mut args = vec!["--sort=path", "-m2"];
        args.extend(choices.iter().map(|i| flags[*i]));
        args.extend(["-e", queries[q], "."]);
        repo.compare(&args);
        Ok(())
    })
    .unwrap();
}
