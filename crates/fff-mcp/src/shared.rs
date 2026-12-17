use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub(crate) const SHARED_ENV: &str = "FFF_MCP_SHARED";
const SUPERVISE_FLAG: &str = "--shared-supervise";
const START_BUDGET: Duration = Duration::from_secs(60);
const INIT_ID: &str = "fff-shared-init";
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FFF_GIT_HASH"), ")");

// Runs the stdio proxy against the shared server for base_path. Returns false
// when the shared server could not be reached, so the caller serves locally.
pub(crate) fn proxy_to_daemon(base_path: &str) -> bool {
    let args = child_args();
    let dir = match state_dir(base_path, &args) {
        Ok(dir) => dir,
        Err(e) => {
            tracing::warn!("shared mode unavailable, serving locally: {e}");
            return false;
        }
    };
    // Held for the whole session: the supervisor counts clients by this lock.
    let clients =
        match open_lock(&dir.join("clients.lock")).and_then(|f| f.lock_shared().map(|_| f)) {
            Ok(file) => file,
            Err(e) => {
                tracing::warn!("shared mode unavailable, serving locally: {e}");
                return false;
            }
        };
    let Some(sock) = ensure_supervisor(&dir, base_path, &args) else {
        return false;
    };
    match UnixStream::connect(&sock) {
        Ok(conn) => {
            relay(conn);
            drop(clients);
            true
        }
        Err(e) => {
            tracing::warn!("shared server refused connection, serving locally: {e}");
            false
        }
    }
}

pub(crate) fn supervise(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let (state, sock) = (dir.join("state.json"), dir.join("mux.sock"));
    let _ = fs::remove_file(&state);
    let _ = fs::remove_file(&sock);
    let mux = Arc::new(Mux::new(dir.to_path_buf(), child_args()));
    // Held until cleanup ends, so new clients wait and then start a fresh supervisor.
    let clients = open_lock(&dir.join("clients.lock"))?;
    let result = mux.run(&sock, &state, &clients);
    let _ = fs::remove_file(&state);
    let _ = fs::remove_file(&sock);
    mux.stop_child();
    result
}

struct Route {
    session: u64,
    id: Value,
    generation: u64,
}

#[derive(Default)]
struct Router {
    next_id: u64,
    pending: HashMap<u64, Route>,
    by_session: HashMap<(u64, String), u64>,
    tokens: HashMap<u64, (u64, Value)>,
}

impl Router {
    // Gives a session request a server-wide id; returns the message for the server.
    fn request(&mut self, session: u64, mut msg: Value, generation: u64) -> (u64, Value) {
        self.next_id += 1;
        let id = self.next_id;
        let original = std::mem::replace(&mut msg["id"], json!(id));
        if let Some(token) = msg.pointer_mut("/params/_meta/progressToken") {
            let token = std::mem::replace(token, json!(id));
            self.tokens.insert(id, (session, token));
        }
        self.by_session.insert((session, id_key(&original)), id);
        self.pending.insert(
            id,
            Route {
                session,
                id: original,
                generation,
            },
        );
        (id, msg)
    }

    fn cancel(&self, session: u64, mut msg: Value) -> Option<Value> {
        let request = msg.pointer("/params/requestId")?;
        let id = *self.by_session.get(&(session, id_key(request)))?;
        msg["params"]["requestId"] = json!(id);
        Some(msg)
    }

    fn forget(&mut self, id: u64) -> Option<Route> {
        let route = self.pending.remove(&id)?;
        self.by_session.remove(&(route.session, id_key(&route.id)));
        self.tokens.remove(&id);
        Some(route)
    }

    fn response(&mut self, mut msg: Value) -> Option<(u64, Value)> {
        let route = self.forget(msg.get("id")?.as_u64()?)?;
        msg["id"] = route.id;
        Some((route.session, msg))
    }

    // Targeted notifications go to their session; None means broadcast.
    fn notification(&self, mut msg: Value) -> (Option<u64>, Value) {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let target = match method {
            "notifications/progress" => msg
                .pointer("/params/progressToken")
                .and_then(Value::as_u64)
                .and_then(|id| self.tokens.get(&id))
                .map(|(session, token)| (*session, "progressToken", token.clone())),
            "notifications/cancelled" => msg
                .pointer("/params/requestId")
                .and_then(Value::as_u64)
                .and_then(|id| self.pending.get(&id))
                .map(|route| (route.session, "requestId", route.id.clone())),
            _ => None,
        };
        match target {
            Some((session, field, original)) => {
                msg["params"][field] = original;
                (Some(session), msg)
            }
            None => (None, msg),
        }
    }

    fn drop_session(&mut self, session: u64) {
        let ids: Vec<u64> = (self.pending.iter())
            .filter(|(_, route)| route.session == session)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.forget(id);
        }
    }

    fn drop_generation(&mut self, generation: u64) -> Vec<Route> {
        let ids: Vec<u64> = (self.pending.iter())
            .filter(|(_, route)| route.generation == generation)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter().filter_map(|id| self.forget(id)).collect()
    }
}

struct Session {
    out: Mutex<UnixStream>,
}

impl Session {
    fn send(&self, msg: &Value) {
        let mut line = serde_json::to_vec(msg).unwrap_or_default();
        line.push(b'\n');
        if let Ok(mut out) = self.out.lock() {
            let _ = out.write_all(&line);
        }
    }
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    generation: u64,
}

#[derive(Default)]
struct State {
    server: Option<Server>,
    init_result: Option<Value>,
    generation: u64,
    router: Router,
    sessions: HashMap<u64, Arc<Session>>,
}

struct Mux {
    dir: PathBuf,
    args: Vec<OsString>,
    state: Mutex<State>,
    next_session: AtomicU64,
}

impl Mux {
    fn new(dir: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            dir,
            args,
            state: Mutex::default(),
            next_session: AtomicU64::new(0),
        }
    }

    fn run(
        self: &Arc<Self>,
        sock: &Path,
        state: &Path,
        clients: &File,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let child_pid = {
            let mut st = self.lock();
            self.start_child(&mut st)?;
            st.server.as_ref().map(|s| s.child.id())
        };
        let listener = UnixListener::bind(sock)?;
        fs::set_permissions(sock, fs::Permissions::from_mode(0o600))?;
        let mux = self.clone();
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let mux = mux.clone();
                thread::spawn(move || mux.serve(conn));
            }
        });
        write_state(state, std::process::id(), child_pid)?;
        let idle = idle_timeout();
        let mut idle_since: Option<Instant> = None;
        loop {
            if clients.try_lock().is_ok() {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= idle {
                    tracing::info!("no shared clients for {idle:?}, exiting");
                    return Ok(());
                }
                clients.unlock()?;
            } else {
                idle_since = None;
            }
            thread::sleep((idle / 3).clamp(Duration::from_millis(200), Duration::from_secs(5)));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn start_child(self: &Arc<Self>, st: &mut State) -> io::Result<()> {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("fff.log"))?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(&self.args)
            .env_remove(SHARED_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .process_group(0)
            .spawn()?;
        let (mut stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut reader = BufReader::new(stdout);
        let init = handshake(&child, &mut stdin, &mut reader);
        let init = match init {
            Ok(init) => init,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        st.generation += 1;
        let generation = st.generation;
        st.init_result = Some(init);
        tracing::info!(pid = child.id(), generation, "started shared fff-mcp");
        if let Some(pid) = st.server.as_ref().map(|s| s.child.id()) {
            tracing::warn!(pid, "replacing a running fff-mcp");
        }
        st.server = Some(Server {
            child,
            stdin,
            generation,
        });
        let _ = write_state(
            &self.dir.join("state.json"),
            std::process::id(),
            st.server.as_ref().map(|s| s.child.id()),
        );
        let mux = self.clone();
        thread::spawn(move || mux.read_child(reader, generation));
        Ok(())
    }

    fn read_child(self: Arc<Self>, reader: BufReader<ChildStdout>, generation: u64) {
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if let Ok(msg @ Value::Object(_)) = serde_json::from_str(&line) {
                self.on_child_message(msg, generation);
            }
        }
        let (lost, code) = {
            let mut st = self.lock();
            let mut code = None;
            if st
                .server
                .as_ref()
                .is_some_and(|s| s.generation == generation)
            {
                let mut server = st.server.take().unwrap();
                code = server.child.wait().ok().and_then(|s| s.code());
                let _ = write_state(&self.dir.join("state.json"), std::process::id(), None);
            }
            let lost: Vec<_> = (st.router.drop_generation(generation).into_iter())
                .filter_map(|route| Some((st.sessions.get(&route.session)?.clone(), route.id)))
                .collect();
            (lost, code)
        };
        tracing::info!(?code, pending = lost.len(), "shared fff-mcp exited");
        for (session, id) in lost {
            session.send(&rpc_error(
                id,
                "fff-mcp exited; the next request starts it again",
            ));
        }
    }

    fn on_child_message(&self, msg: Value, generation: u64) {
        if msg.get("method").is_some() && msg.get("id").is_some() {
            // Server-to-client requests cannot pick one of several sessions.
            let reply = json!({"jsonrpc": "2.0", "id": msg["id"], "error": {
                "code": -32601, "message": "server-to-client requests are not supported in shared mode"}});
            let mut st = self.lock();
            if let Some(server) = st.server.as_mut().filter(|s| s.generation == generation) {
                let _ = write_line(&mut server.stdin, &reply);
            }
            return;
        }
        let (targets, msg) = {
            let mut st = self.lock();
            let (target, msg) = if msg.get("method").is_some() {
                st.router.notification(msg)
            } else {
                match st.router.response(msg) {
                    Some((session, msg)) => (Some(session), msg),
                    None => return,
                }
            };
            let targets: Vec<_> = match target {
                Some(session) => st.sessions.get(&session).cloned().into_iter().collect(),
                None => st.sessions.values().cloned().collect(),
            };
            (targets, msg)
        };
        for session in targets {
            session.send(&msg);
        }
    }

    fn on_session_message(self: &Arc<Self>, session: u64, out: &Session, msg: Value) {
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let id = msg.get("id").cloned();
        if method == "initialize" && id.is_some() {
            let result = self.lock().init_result.clone();
            out.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
            return;
        }
        if method.is_empty() || method == "notifications/initialized" {
            return;
        }
        let failure = {
            let mut st = self.lock();
            let mut failure = None;
            // A dying child can still look alive; on a failed write, replace it once.
            for retry in [false, true] {
                if retry && let Some(mut dead) = st.server.take() {
                    let _ = dead.child.kill();
                    let _ = dead.child.wait();
                }
                let alive =
                    (st.server.as_mut()).is_some_and(|s| matches!(s.child.try_wait(), Ok(None)));
                if !alive && let Err(e) = self.start_child(&mut st) {
                    failure = Some(e);
                    break;
                }
                let generation = st.generation;
                let (routed, forward) = if id.is_some() {
                    let (routed, forward) = st.router.request(session, msg.clone(), generation);
                    (Some(routed), forward)
                } else if method == "notifications/cancelled" {
                    match st.router.cancel(session, msg.clone()) {
                        Some(forward) => (None, forward),
                        None => return,
                    }
                } else {
                    (None, msg.clone())
                };
                let server = st.server.as_mut().expect("started above");
                match write_line(&mut server.stdin, &forward) {
                    Ok(()) => {
                        failure = None;
                        break;
                    }
                    Err(e) => {
                        if let Some(routed) = routed {
                            st.router.forget(routed);
                        }
                        failure = Some(e);
                    }
                }
            }
            failure
        };
        if let (Some(e), Some(id)) = (failure, id) {
            out.send(&rpc_error(id, &format!("could not reach fff-mcp: {e}")));
        }
    }

    fn serve(self: Arc<Self>, conn: UnixStream) {
        let Ok(out) = conn.try_clone() else { return };
        let session = self.next_session.fetch_add(1, Ordering::Relaxed);
        let out = Arc::new(Session {
            out: Mutex::new(out),
        });
        self.lock().sessions.insert(session, out.clone());
        for line in BufReader::new(conn).lines() {
            let Ok(line) = line else { break };
            if let Ok(msg @ Value::Object(_)) = serde_json::from_str(&line) {
                self.on_session_message(session, &out, msg);
            }
        }
        let mut st = self.lock();
        st.sessions.remove(&session);
        st.router.drop_session(session);
    }

    fn stop_child(&self) {
        let Some(mut server) = self.lock().server.take() else {
            return;
        };
        let group = server.child.id() as libc::pid_t;
        unsafe { libc::killpg(group, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(server.child.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(100));
        }
        unsafe { libc::killpg(group, libc::SIGKILL) };
        let _ = server.child.wait();
    }
}

fn handshake(
    child: &Child,
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
) -> io::Result<Value> {
    // Kill the child if it never answers, which ends the read below.
    let (done, timer) = mpsc::channel::<()>();
    let pid = child.id() as libc::pid_t;
    thread::spawn(move || {
        if let Err(mpsc::RecvTimeoutError::Timeout) = timer.recv_timeout(START_BUDGET) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    });
    let result = (|| {
        write_line(
            stdin,
            &json!({"jsonrpc": "2.0", "id": INIT_ID, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "fff-mcp-shared", "version": VERSION}}}),
        )?;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err(io::Error::other("fff-mcp exited before initialize"));
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg.get("id") == Some(&json!(INIT_ID)) && msg.get("method").is_none() {
                let result = msg.get("result").cloned().ok_or_else(|| {
                    io::Error::other(format!("initialize failed: {}", msg["error"]))
                })?;
                write_line(
                    stdin,
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                )?;
                return Ok(result);
            }
        }
    })();
    let _ = done.send(());
    result
}

fn ensure_supervisor(dir: &Path, base_path: &str, args: &[OsString]) -> Option<PathBuf> {
    let sock = dir.join("mux.sock");
    let start = open_lock(&dir.join("start.lock")).and_then(|f| f.lock().map(|_| f));
    let Ok(_start) = start else {
        tracing::warn!("could not take the shared start lock, serving locally");
        return None;
    };
    if UnixStream::connect(&sock).is_ok() {
        return Some(sock);
    }
    if let Some(pid) = read_state(dir) {
        // Alive but not accepting: replace it.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && unsafe { libc::kill(pid, 0) } == 0 {
            thread::sleep(Duration::from_millis(100));
        }
    }
    let spawned = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("supervisor.log"))
        .and_then(|log| {
            let mut command = Command::new(std::env::current_exe()?);
            command
                .arg(SUPERVISE_FLAG)
                .arg(dir)
                .args(args)
                .current_dir(base_path)
                .env_remove(SHARED_ENV)
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log);
            unsafe {
                command.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            command.spawn()
        });
    let mut supervisor = match spawned {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!("could not start the shared server, serving locally: {e}");
            return None;
        }
    };
    let deadline = Instant::now() + START_BUDGET;
    while Instant::now() < deadline {
        if UnixStream::connect(&sock).is_ok() {
            return Some(sock);
        }
        if matches!(supervisor.try_wait(), Ok(Some(_))) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    tracing::warn!(
        "shared server did not start, serving locally (see {}/supervisor.log)",
        dir.display()
    );
    None
}

fn relay(conn: UnixStream) {
    let closing = Arc::new(AtomicBool::new(false));
    let down = conn.try_clone();
    let down_closing = closing.clone();
    if let Ok(mut down) = down {
        thread::spawn(move || {
            // Plain read/write: io::copy may splice into a pipe and hold partial replies.
            let mut buf = [0u8; 64 * 1024];
            let mut stdout = io::stdout().lock();
            while let Ok(n @ 1..) = down.read(&mut buf) {
                if stdout
                    .write_all(&buf[..n])
                    .and_then(|_| stdout.flush())
                    .is_err()
                {
                    break;
                }
            }
            if !down_closing.load(Ordering::Relaxed) {
                eprintln!("fff-mcp: lost the shared server");
                std::process::exit(1);
            }
        });
    }
    let mut up = &conn;
    let mut line = Vec::new();
    let mut stdin = io::stdin().lock();
    while stdin.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
        if !line.trim_ascii().is_empty() {
            if line.last() != Some(&b'\n') {
                line.push(b'\n');
            }
            if up.write_all(&line).is_err() {
                break;
            }
        }
        line.clear();
    }
    closing.store(true, Ordering::Relaxed);
    let _ = conn.shutdown(std::net::Shutdown::Both);
}

fn child_args() -> Vec<OsString> {
    without_shared_flags(std::env::args_os().skip(1))
}

fn without_shared_flags(raw: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut raw = raw.into_iter().peekable();
    while let Some(arg) = raw.next() {
        let text = arg.to_string_lossy();
        if text == SUPERVISE_FLAG {
            raw.next();
        } else if text == "--shared" {
            raw.next_if(is_boolish);
        } else if !text.starts_with("--shared=") {
            args.push(arg);
        }
    }
    args
}

fn state_dir(base_path: &str, args: &[OsString]) -> io::Result<PathBuf> {
    let mut hasher = DefaultHasher::new();
    (fs::canonicalize(base_path)?, VERSION, args).hash(&mut hasher);
    let root = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir.join("fff-mcp"),
        _ => std::env::temp_dir().join(format!("fff-mcp-{}", unsafe { libc::getuid() })),
    };
    let dir = root.join(format!("{:016x}", hasher.finish()));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir)
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn read_state(dir: &Path) -> Option<libc::pid_t> {
    let data: Value = serde_json::from_slice(&fs::read(dir.join("state.json")).ok()?).ok()?;
    let pid = data.get("pid")?.as_i64()? as libc::pid_t;
    (pid > 1 && unsafe { libc::kill(pid, 0) } == 0).then_some(pid)
}

fn write_state(path: &Path, pid: u32, child: Option<u32>) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, json!({"pid": pid, "fff_pid": child}).to_string())?;
    fs::rename(tmp, path)
}

fn write_line(out: &mut impl Write, msg: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()
}

fn rpc_error(id: Value, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})
}

// Same spellings as clap's BoolishValueParser.
fn is_boolish(value: &OsString) -> bool {
    let value = value.to_string_lossy().to_ascii_lowercase();
    matches!(
        value.as_str(),
        "y" | "yes" | "t" | "true" | "on" | "1" | "n" | "no" | "f" | "false" | "off" | "0"
    )
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

fn idle_timeout() -> Duration {
    if cfg!(debug_assertions)
        && let Some(ms) = std::env::var("FFF_MCP_TEST_SHARED_IDLE_MS")
            .ok()
            .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(300)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: Value, token: Option<&str>) -> Value {
        let mut msg =
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "grep"}});
        if let Some(token) = token {
            msg["params"]["_meta"] = json!({"progressToken": token});
        }
        msg
    }

    #[test]
    fn same_ids_from_two_sessions_get_distinct_server_ids() {
        let mut router = Router::default();
        let (a, to_server_a) = router.request(1, call(json!(1), None), 1);
        let (b, to_server_b) = router.request(2, call(json!(1), None), 1);
        assert_ne!(to_server_a["id"], to_server_b["id"]);
        let (session, reply) = router
            .response(json!({"jsonrpc": "2.0", "id": b, "result": {}}))
            .unwrap();
        assert_eq!((session, reply["id"].clone()), (2, json!(1)));
        let (session, _) = router
            .response(json!({"jsonrpc": "2.0", "id": a, "result": {}}))
            .unwrap();
        assert_eq!(session, 1);
        assert!(
            router
                .response(json!({"jsonrpc": "2.0", "id": a, "result": {}}))
                .is_none()
        );
    }

    #[test]
    fn progress_and_cancel_are_mapped_both_ways() {
        let mut router = Router::default();
        let (a, sent_a) = router.request(1, call(json!("x"), Some("p")), 1);
        let (_, sent_b) = router.request(2, call(json!("x"), Some("p")), 1);
        assert_ne!(
            sent_a["params"]["_meta"]["progressToken"],
            sent_b["params"]["_meta"]["progressToken"]
        );

        let progress = json!({"method": "notifications/progress", "params": {"progressToken": a, "progress": 1}});
        let (target, msg) = router.notification(progress);
        assert_eq!(
            (target, msg["params"]["progressToken"].clone()),
            (Some(1), json!("p"))
        );

        let cancel = json!({"method": "notifications/cancelled", "params": {"requestId": "x"}});
        assert_eq!(
            router.cancel(1, cancel.clone()).unwrap()["params"]["requestId"],
            json!(a)
        );
        assert!(router.cancel(3, cancel).is_none());

        let (target, msg) = router
            .notification(json!({"method": "notifications/cancelled", "params": {"requestId": a}}));
        assert_eq!(
            (target, msg["params"]["requestId"].clone()),
            (Some(1), json!("x"))
        );
        assert_eq!(
            router
                .notification(json!({"method": "notifications/tools/list_changed"}))
                .0,
            None
        );
    }

    #[test]
    fn lost_server_and_closed_session_release_their_requests() {
        let mut router = Router::default();
        router.request(1, call(json!(1), Some("p")), 1);
        let (kept, _) = router.request(2, call(json!(2), None), 2);
        let lost = router.drop_generation(1);
        assert_eq!(
            lost.iter()
                .map(|r| (r.session, r.id.clone()))
                .collect::<Vec<_>>(),
            [(1, json!(1))]
        );
        assert!(router.tokens.is_empty());
        router.drop_session(2);
        assert!(router.pending.is_empty() && router.by_session.is_empty());
        assert!(router.forget(kept).is_none());
    }

    #[test]
    fn child_args_drop_shared_flags() {
        let args = |raw: &[&str]| without_shared_flags(raw.iter().map(OsString::from));
        let expected = ["--no-update-check", "/repo"];
        assert_eq!(
            args(&[
                "--shared",
                "--no-update-check",
                SUPERVISE_FLAG,
                "/tmp/x",
                "/repo"
            ]),
            expected
        );
        assert_eq!(
            args(&["--shared=1", "--no-update-check", "/repo"]),
            expected
        );
        assert_eq!(
            args(&["--no-update-check", "--shared", "true", "/repo"]),
            expected
        );
    }
}
