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
}

impl Client {
    fn spawn(repo: &Path, run: &Path) -> Self {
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
    let pid = |key: &str| data[key].as_u64().map(|pid| pid as u32);
    (pid("pid").unwrap(), pid("fff_pid"))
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
