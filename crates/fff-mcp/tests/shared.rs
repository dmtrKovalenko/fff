#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_fff-mcp");
const IDLE_MS: u64 = 1500;

struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<Value>,
    _unread: Option<std::process::ChildStdout>,
}

impl Client {
    fn spawn(repo: &Path, run: &Path) -> Self {
        Self::start(repo, run, true)
    }

    // Leaves stdout unread, like a host that stopped reading.
    fn stalled(repo: &Path, run: &Path) -> Self {
        Self::start(repo, run, false)
    }

    fn start(repo: &Path, run: &Path, read: bool) -> Self {
        let mut child = Command::new(BIN)
            .arg(repo)
            .args(["--shared", "--no-update-check", "--no-warmup", "--no-watch"])
            .arg("--log-file")
            .arg(run.join("fff.log"))
            .current_dir(repo)
            .env("XDG_RUNTIME_DIR", run)
            .env("FFF_MCP_TEST_SHARED_IDLE_MS", IDLE_MS.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        if !read {
            return Self {
                child,
                stdin,
                lines,
                _unread: Some(stdout),
            };
        }
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(msg) = serde_json::from_str(&line) {
                    let _ = tx.send(msg);
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            _unread: None,
        }
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn reply(&self, id: &Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(msg) if msg.get("id") == Some(id) && msg.get("method").is_none() => return msg,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        panic!("no reply to {id}");
    }

    fn handshake(&mut self) {
        self.send(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}));
        assert!(self.reply(&json!(0)).get("result").is_some());
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }

    fn find(&mut self, id: i64, query: &str) -> String {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "find_files", "arguments": {"query": query}}}));
        first_line(&self.reply(&json!(id)))
    }

    fn call(&mut self, id: i64, arguments: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "find_files", "arguments": arguments}}));
        self.reply(&json!(id))
    }

    fn close(mut self) {
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "client did not exit after stdin closed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn sessions_share_one_server() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, run) = (tmp.path().join("repo"), tmp.path().join("run"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(repo.join("alpha_file.txt"), "alpha").unwrap();
    std::fs::write(repo.join("beta_file.txt"), "beta").unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );

    // Started together: without the start lock two supervisors would race.
    let (mut one, mut two) = (Client::spawn(&repo, &run), Client::spawn(&repo, &run));
    one.handshake();
    two.handshake();
    let dir = state_dir(&run);
    let (supervisor, server) = state(&dir);
    let server = server.unwrap();
    assert_eq!(
        children(supervisor),
        [server],
        "one fff-mcp serves both sessions"
    );

    // Both sessions use id 1 at the same time.
    for (client, query) in [(&mut one, "alpha"), (&mut two, "beta")] {
        client.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "find_files", "arguments": {"query": query}}}));
    }
    assert!(first_line(&one.reply(&json!(1))).contains("alpha_file"));
    assert!(first_line(&two.reply(&json!(1))).contains("beta_file"));

    // A killed server is replaced on the next request.
    unsafe { libc::kill(server as i32, libc::SIGKILL) };
    wait_until(|| state(&dir).1.is_none(), "supervisor to notice the exit");
    assert!(one.find(2, "alpha").contains("alpha_file"));
    let replacement = state(&dir).1.unwrap();
    assert_ne!(replacement, server);
    assert_eq!(children(supervisor), [replacement]);
    assert!(two.find(2, "beta").contains("beta_file"));

    // The supervisor stays while any session is open and exits once idle.
    // Release builds ignore the short test idle timeout.
    if !cfg!(debug_assertions) {
        return;
    }
    one.close();
    std::thread::sleep(Duration::from_millis(IDLE_MS * 2));
    assert!(
        running(supervisor),
        "supervisor exited while a session was open"
    );
    two.close();
    wait_until(
        || !running(supervisor) && !running(replacement),
        "idle supervisor to exit",
    );
    assert!(!dir.join("state.json").exists());
}

fn fixture(files: usize) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, run) = (tmp.path().join("repo"), tmp.path().join("run"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    for i in 0..files {
        std::fs::write(repo.join(format!("file_{i:02}.txt")), "x").unwrap();
    }
    std::fs::write(repo.join("cursor: abc.txt"), "needle").unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    (tmp, repo, run)
}

// File paths of a find_files page, without its count and cursor lines.
fn paths(reply: &Value) -> Vec<String> {
    let lines = text(reply).lines();
    let paths: Vec<_> = lines
        .filter(|l| l.starts_with("file_"))
        .map(str::to_owned)
        .collect();
    assert!(!paths.is_empty(), "empty page: {reply}");
    paths
}

fn disjoint(a: &[String], b: &[String]) -> bool {
    a.iter().all(|path| !b.contains(path))
}

fn text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("error reply: {reply}"))
}

// The cursor is the last line; a file named "cursor: ..." can appear above it.
fn cursor(reply: &Value) -> String {
    let line = text(reply)
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("cursor: "));
    line.unwrap_or_else(|| panic!("no cursor in {reply}"))
        .to_owned()
}

#[test]
fn cursors_stay_per_session_and_expire_with_the_server() {
    let (_tmp, repo, run) = fixture(30);
    let (mut one, mut two) = (Client::spawn(&repo, &run), Client::spawn(&repo, &run));
    one.handshake();
    two.handshake();
    let page = json!({"query": "file", "max_results": 5});
    let first = one.call(1, page.clone());
    let mine = cursor(&first);

    // Another session pages through more searches than one cursor store holds.
    for id in 0..20 {
        let reply = two.call(10 + id, page.clone());
        let more = json!({"query": "file", "max_results": 5, "cursor": cursor(&reply)});
        let next = two.call(100 + id, more);
        assert!(
            disjoint(&paths(&reply), &paths(&next)),
            "page two repeats page one"
        );
    }
    let next = one.call(
        2,
        json!({"query": "file", "max_results": 5, "cursor": mine.clone()}),
    );
    assert!(
        disjoint(&paths(&first), &paths(&next)),
        "the cursor still points at page two"
    );

    // Results reach the session as the server wrote them.
    // A grep file header is the bare path, the same shape as a cursor line.
    one.send(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "grep", "arguments": {"query": "needle"}}}));
    let named = one.reply(&json!(5));
    assert!(
        text(&named).lines().any(|l| l == "cursor: abc.txt"),
        "file name changed: {named}"
    );

    let dir = state_dir(&run);
    let server = state(&dir).1.unwrap();
    unsafe { libc::kill(server as i32, libc::SIGKILL) };
    wait_until(|| state(&dir).1.is_none(), "supervisor to notice the exit");
    let stale = one.call(
        3,
        json!({"query": "file", "max_results": 5, "cursor": mine}),
    );
    assert_eq!(stale["error"]["code"], -32602, "expired cursor: {stale}");
    assert!(text(&one.call(4, page)).contains("file_"));
    one.close();
    two.close();
}

#[test]
fn a_session_that_stops_reading_does_not_block_others() {
    let (_tmp, repo, run) = fixture(30);
    let (slow, mut fast) = (Client::stalled(&repo, &run), Client::spawn(&repo, &run));
    fast.handshake();
    let Client {
        child: mut slow_child,
        stdin: mut slow_stdin,
        _unread: slow_stdout,
        ..
    } = slow;
    // Never read the replies: pipe, socket and queue fill up. The flood runs on its own
    // thread so a blocked write cannot stall the checks below.
    let flood = std::thread::spawn(move || {
        for id in 0..5000 {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "find_files", "arguments": {"query": "", "max_results": 50}}});
            if writeln!(slow_stdin, "{request}")
                .and_then(|_| slow_stdin.flush())
                .is_err()
            {
                break;
            }
        }
    });
    assert!(text(&fast.call(1, json!({"query": "file_01"}))).contains("file_01"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while slow_child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let dropped = slow_child.try_wait().unwrap().is_some();
    if !dropped {
        let _ = slow_child.kill();
        let _ = slow_child.wait();
    }
    drop(slow_stdout);
    flood.join().unwrap();
    assert!(dropped, "the stalled session was not dropped");
    assert!(text(&fast.call(2, json!({"query": "file_02"}))).contains("file_02"));
    fast.close();
}

fn first_line(reply: &Value) -> String {
    let text = reply["result"]["content"][0]["text"].as_str();
    text.unwrap_or_else(|| panic!("error reply: {reply}"))
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn state_dir(run: &Path) -> PathBuf {
    let dirs: Vec<_> = std::fs::read_dir(run.join("fff-mcp"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(dirs.len(), 1, "one shared state directory: {dirs:?}");
    dirs.into_iter().next().unwrap()
}

fn state(dir: &Path) -> (u32, Option<u32>) {
    let data: Value =
        serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
    let pid = |value: &Value| value.as_u64().map(|pid| pid as u32);
    // Children are listed oldest first; the last one is the newest.
    let child = data["children"].as_array().and_then(|c| c.last());
    (pid(&data["pid"]).unwrap(), child.and_then(|c| pid(&c[0])))
}

fn children(parent: u32) -> Vec<u32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if running(pid) && stat(pid).and_then(|s| s.get(1)?.parse::<u32>().ok()) == Some(parent) {
            found.push(pid);
        }
    }
    found
}

// Fields after the command name: state, ppid, ...
fn stat(pid: u32) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(
        text.rsplit_once(')')?
            .1
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
    )
}

fn running(pid: u32) -> bool {
    stat(pid).is_some_and(|s| s[0] != "Z")
}

fn wait_until(mut done: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_home_reached_through_a_symlink_is_refused_as_in_local_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let (real, home, run) = (
        tmp.path().join("real-home"),
        tmp.path().join("home"),
        tmp.path().join("run"),
    );
    std::fs::create_dir_all(&real).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(real.join("private.txt"), "x").unwrap();
    std::os::unix::fs::symlink(&real, &home).unwrap();
    let mut client = Command::new(BIN)
        .arg(&home)
        .args(["--shared", "--no-update-check", "--no-warmup", "--no-watch"])
        .arg("--enable-home-scan=false")
        .arg("--log-file")
        .arg(run.join("fff.log"))
        .current_dir(&home)
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &run)
        .env("FFF_MCP_TEST_SHARED_IDLE_MS", IDLE_MS.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Served locally, fff refuses the home directory and exits.
    let mut status = None;
    wait_until(
        || {
            status = client.try_wait().unwrap();
            status.is_some()
        },
        "fff-mcp to refuse the home directory",
    );
    assert!(!status.unwrap().success());
    assert!(
        !run.join("fff-mcp").exists(),
        "a shared server was started for the home directory"
    );
}

#[test]
fn sessions_continue_after_the_supervisor_dies() {
    let (_tmp, repo, run) = fixture(5);
    let (mut one, mut two) = (Client::spawn(&repo, &run), Client::spawn(&repo, &run));
    one.handshake();
    two.handshake();
    let dir = state_dir(&run);
    let (supervisor, _) = state(&dir);
    unsafe { libc::kill(supervisor as i32, libc::SIGKILL) };

    // Each relay finds or starts a new supervisor and keeps serving its host. A request
    // that was in flight while it reconnected gets -32603 and can simply be sent again.
    let find = |client: &mut Client, id: i64| {
        for attempt in 0..3 {
            let reply = client.call(id * 10 + attempt, json!({"query": "file_01"}));
            if reply["error"]["code"] != -32603 {
                return reply;
            }
        }
        panic!("no reply after the supervisor died");
    };
    assert!(text(&find(&mut one, 1)).contains("file_01"));
    assert!(text(&find(&mut two, 2)).contains("file_01"));
    assert_ne!(
        state(&dir).0,
        supervisor,
        "a new supervisor serves the sessions"
    );
    assert!(one.child.try_wait().unwrap().is_none(), "the relay exited");
    one.close();
    two.close();
}

#[test]
fn a_restarted_child_keeps_the_original_root() {
    let tmp = tempfile::tempdir().unwrap();
    let (plain, run) = (tmp.path().join("plain"), tmp.path().join("run"));
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(plain.join("inside_root.txt"), "x").unwrap();
    let mut one = Client::spawn(&plain, &run);
    one.handshake();
    assert!(text(&one.call(1, json!({"query": "inside_root"}))).contains("inside_root.txt"));

    // The folder above becomes a Git repository with files of its own.
    std::fs::write(tmp.path().join("outside_root.txt"), "x").unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .status()
        .unwrap();
    assert!(init.success());

    let dir = state_dir(&run);
    unsafe { libc::kill(state(&dir).1.unwrap() as i32, libc::SIGKILL) };
    wait_until(|| state(&dir).1.is_none(), "supervisor to notice the exit");
    let reply = one.call(2, json!({"query": "outside_root"}));
    assert!(
        !text(&reply).contains("outside_root.txt"),
        "the new child indexes the parent repository: {reply}"
    );
    assert!(text(&one.call(3, json!({"query": "inside_root"}))).contains("inside_root.txt"));
    one.close();
}

#[test]
fn a_terminated_supervisor_stops_its_child_before_releasing_the_key() {
    let (_tmp, repo, run) = fixture(3);
    let mut one = Client::spawn(&repo, &run);
    one.handshake();
    let dir = state_dir(&run);
    let (supervisor, child) = state(&dir);
    let child = child.unwrap();
    let owner = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("owner.lock"))
        .unwrap();
    // A stopped child cannot exit on its own when its input closes, so only the
    // supervisor's cleanup ends it.
    unsafe { libc::kill(child as i32, libc::SIGSTOP) };
    unsafe { libc::kill(supervisor as i32, libc::SIGTERM) };
    // The key is free only after the child is gone, so a successor never overlaps it.
    wait_until(|| owner.try_lock().is_ok(), "owner.lock to be released");
    assert!(
        !running(child),
        "the child outlived the supervisor's ownership"
    );
    owner.unlock().unwrap();
    one.close();
}
