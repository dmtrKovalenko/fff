mod router;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};

use router::{Router, Target, negotiate};

const SUPERVISE_FLAG: &str = "--shared-supervise";
// Options already passed as flags; the child must not read stale values from the environment.
const FLAG_ENVS: &[&str] = &[
    "FFF_MCP_SHARED",
    "FFF_MAX_CACHED_FILES",
    "FFF_FULL_PARALLEL_INDEXING",
    "FFF_ENABLE_HOME_SCAN",
    "FFF_ENABLE_ROOT_SCAN",
    "FFF_MCP_IDLE_TIMEOUT_SECS",
];
const START_BUDGET: Duration = Duration::from_secs(60);
const SESSION_QUEUE: usize = 256;
const INIT_ID: &str = "fff-shared-init";
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FFF_GIT_HASH"), ")");

// Relays stdio to the shared server for these resolved child arguments.
// Returns false before reading stdin when the shared server is unavailable.
pub(crate) fn proxy_to_daemon(base_path: &Path, args: Vec<OsString>) -> bool {
    match connect(base_path, &args) {
        Ok((up, down, clients)) => {
            relay(up, down);
            drop(clients);
            true
        }
        Err(e) => {
            tracing::warn!("shared mode unavailable, serving locally: {e}");
            false
        }
    }
}

pub(crate) fn supervise(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    // Owned for the whole lifetime; a second supervisor for this key exits here.
    let owner = open_lock(&dir.join("owner.lock"))?;
    if owner.try_lock().is_err() {
        return Ok(());
    }
    let (state, sock) = (dir.join("state.json"), dir.join("mux.sock"));
    let _ = fs::remove_file(&state);
    let _ = fs::remove_file(&sock);
    let program = std::env::current_exe()?;
    let mux = Arc::new(Mux::new(
        dir.to_path_buf(),
        program,
        supervisor_child_args(),
    ));
    // Held until cleanup ends, so new clients wait and then start a fresh supervisor.
    let clients = open_lock(&dir.join("clients.lock"))?;
    let result = mux.run(&sock, &clients);
    let _ = fs::remove_file(&state);
    let _ = fs::remove_file(&sock);
    mux.stop_child();
    drop(owner);
    result
}

fn connect(base_path: &Path, args: &[OsString]) -> io::Result<(UnixStream, UnixStream, File)> {
    let dir = state_dir(args)?;
    // Held for the whole session: the supervisor counts clients by this lock.
    let clients = open_lock(&dir.join("clients.lock"))?;
    clients.lock_shared()?;
    let sock = ensure_supervisor(&dir, base_path, args)?;
    let up = UnixStream::connect(sock)?;
    let down = up.try_clone()?;
    Ok((up, down, clients))
}

struct Session {
    queue: SyncSender<Vec<u8>>,
    conn: UnixStream,
}

impl Session {
    // Never blocks the child reader: a session that stops reading is disconnected.
    fn send(&self, msg: &Value) {
        let mut line = serde_json::to_vec(msg).unwrap_or_default();
        line.push(b'\n');
        if let Err(TrySendError::Full(_)) = self.queue.try_send(line) {
            tracing::warn!("shared session is not reading its replies, disconnecting it");
            let _ = self.conn.shutdown(std::net::Shutdown::Both);
        }
    }
}

struct Server {
    child: Child,
    // Written outside the state lock: the child-output reader needs that lock,
    // and a child blocked on full stdout stops reading stdin.
    stdin: Arc<Mutex<ChildStdin>>,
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
    program: PathBuf,
    args: Vec<OsString>,
    state: Mutex<State>,
    next_session: AtomicU64,
    last_active: Mutex<Instant>,
}

impl Mux {
    fn new(dir: PathBuf, program: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            dir,
            program,
            args,
            state: Mutex::default(),
            next_session: AtomicU64::new(0),
            last_active: Mutex::new(Instant::now()),
        }
    }

    fn run(
        self: &Arc<Self>,
        sock: &Path,
        clients: &File,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.start_child(&mut self.lock())?;
        let listener = UnixListener::bind(sock)?;
        fs::set_permissions(sock, fs::Permissions::from_mode(0o600))?;
        let mux = self.clone();
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let mux = mux.clone();
                thread::spawn(move || mux.serve(conn));
            }
        });
        self.publish(&self.lock());
        let idle = idle_timeout();
        loop {
            if clients.try_lock().is_ok() {
                let since = *self.last_active.lock().unwrap_or_else(|e| e.into_inner());
                if since.elapsed() >= idle {
                    tracing::info!("no shared clients for {idle:?}, exiting");
                    return Ok(());
                }
                clients.unlock()?;
            } else {
                self.touch();
            }
            thread::sleep((idle / 3).clamp(Duration::from_millis(200), Duration::from_secs(5)));
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Idle time counts from the last moment a session was seen.
    fn touch(&self) {
        *self.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    // Called with the state lock held, so the file always matches the current child.
    fn publish(&self, st: &State) {
        let child = st.server.as_ref().map(|s| s.child.id());
        let me = std::process::id();
        let start = process_start(me as i32);
        let data = json!({"pid": me, "start": start, "fff_pid": child});
        let (path, tmp) = (self.dir.join("state.json"), self.dir.join("state.tmp"));
        if let Err(e) = fs::write(&tmp, data.to_string()).and_then(|_| fs::rename(&tmp, &path)) {
            tracing::warn!("could not write {}: {e}", path.display());
        }
    }

    fn start_child(self: &Arc<Self>, st: &mut State) -> io::Result<()> {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("fff.log"))?;
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .process_group(0);
        for name in FLAG_ENVS {
            command.env_remove(name);
        }
        let mut child = command.spawn()?;
        let (mut stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let mut reader = BufReader::new(stdout);
        let init = match handshake(&child, &mut stdin, &mut reader) {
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
        st.server = Some(Server {
            child,
            stdin: Arc::new(Mutex::new(stdin)),
            generation,
        });
        self.publish(st);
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
        // Nothing that waits for the child runs under the state lock: a child that closed
        // its output can take a while to exit, and every session needs that lock.
        let (server, lost) = {
            let mut st = self.lock();
            let server = (st.server)
                .take_if(|s| s.generation == generation)
                .inspect(|_| self.publish(&st));
            let lost: Vec<_> = (st.router.drop_generation(generation).into_iter())
                .filter_map(|route| Some((st.sessions.get(&route.session)?.clone(), route.id)))
                .collect();
            (server, lost)
        };
        for (session, id) in &lost {
            session.send(&rpc_error(
                id.clone(),
                -32603,
                "fff-mcp exited; the next request starts it again",
            ));
        }
        let code = server.map(|mut server| stop_group(&mut server.child, Duration::from_secs(1)));
        tracing::info!(?code, pending = lost.len(), "shared fff-mcp exited");
    }

    fn on_child_message(&self, msg: Value, generation: u64) {
        if msg.get("method").is_some() && msg.get("id").is_some() {
            // Server-to-client requests cannot pick one of several sessions.
            let reply = rpc_error(
                msg["id"].clone(),
                -32601,
                "server-to-client requests are not supported in shared mode",
            );
            let stdin = (self.lock().server.as_ref())
                .filter(|s| s.generation == generation)
                .map(|s| s.stdin.clone());
            // Written from another thread: this reader must keep draining the child's
            // output, or a child blocked on output never reads this reply.
            if let Some(stdin) = stdin {
                thread::spawn(move || write_line(&mut *lock(&stdin), &reply));
            }
            return;
        }
        let (targets, msg) = {
            let mut st = self.lock();
            let (target, msg) = if msg.get("method").is_some() {
                st.router.notification(msg)
            } else {
                match st.router.response(msg) {
                    Some((session, msg)) => (Target::Session(session), msg),
                    None => return,
                }
            };
            let targets: Vec<_> = match target {
                Target::Session(session) => {
                    st.sessions.get(&session).cloned().into_iter().collect()
                }
                Target::All => st.sessions.values().cloned().collect(),
                Target::Nobody => Vec::new(),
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
        if method == "initialize"
            && let Some(id) = id
        {
            let init = self.lock().init_result.clone().unwrap_or_default();
            let reply = match negotiate(&init, msg.pointer("/params/protocolVersion")) {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(e) => rpc_error(id, -32602, &e),
            };
            out.send(&reply);
            return;
        }
        if method.is_empty() || method == "notifications/initialized" {
            return;
        }
        let mut failure = None;
        let mut failed = None;
        // A dying child can still look alive; on a failed write, replace it once.
        for _ in 0..2 {
            let (stdin, generation, routed, forward) = {
                let mut st = self.lock();
                let stale = st.server.as_ref().map(|s| s.generation) == failed && failed.is_some();
                if stale && let Some(mut dead) = st.server.take() {
                    self.publish(&st);
                    // Reaped on its own thread, outside the state lock.
                    thread::spawn(move || stop_group(&mut dead.child, Duration::ZERO));
                }
                let alive =
                    (st.server.as_mut()).is_some_and(|s| matches!(s.child.try_wait(), Ok(None)));
                if !alive && let Err(e) = self.start_child(&mut st) {
                    failure = Some((-32603, format!("could not reach fff-mcp: {e}")));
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
                let stdin = st.server.as_ref().expect("started above").stdin.clone();
                (stdin, generation, routed, forward)
            };
            match write_line(&mut *lock(&stdin), &forward) {
                Ok(()) => {
                    failure = None;
                    break;
                }
                Err(e) => {
                    // Whoever removes the route completes the request. If read_child already
                    // answered it because the child exited, there is nothing left to do.
                    let owned =
                        routed.is_none_or(|routed| self.lock().router.forget(routed).is_some());
                    if !owned {
                        return;
                    }
                    failed = Some(generation);
                    failure = Some((-32603, format!("could not reach fff-mcp: {e}")));
                }
            }
        }
        if let (Some((code, message)), Some(id)) = (failure, id) {
            out.send(&rpc_error(id, code, &message));
        }
    }

    fn serve(self: Arc<Self>, conn: UnixStream) {
        let (Ok(reader), Ok(mut writer), Ok(control)) =
            (conn.try_clone(), conn.try_clone(), conn.try_clone())
        else {
            return;
        };
        let (queue, lines) = mpsc::sync_channel::<Vec<u8>>(SESSION_QUEUE);
        thread::spawn(move || {
            for line in lines {
                if writer.write_all(&line).is_err() {
                    break;
                }
            }
            let _ = writer.shutdown(std::net::Shutdown::Both);
        });
        let session = self.next_session.fetch_add(1, Ordering::Relaxed);
        let out = Arc::new(Session {
            queue,
            conn: control,
        });
        self.lock().sessions.insert(session, out.clone());
        self.touch();
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if let Ok(msg @ Value::Object(_)) = serde_json::from_str(&line) {
                self.on_session_message(session, &out, msg);
            }
        }
        let mut st = self.lock();
        st.sessions.remove(&session);
        st.router.drop_session(session);
        drop(st);
        self.touch();
    }

    fn stop_child(&self) {
        let server = self.lock().server.take();
        if let Some(mut server) = server {
            stop_group(&mut server.child, Duration::from_secs(10));
        }
    }
}

// Ends the child's process group: SIGTERM, then SIGKILL after the grace period.
fn stop_group(child: &mut Child, grace: Duration) -> Option<i32> {
    let group = child.id() as libc::pid_t;
    unsafe { libc::killpg(group, libc::SIGTERM) };
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        thread::sleep(Duration::from_millis(50));
    }
    unsafe { libc::killpg(group, libc::SIGKILL) };
    child.wait().ok().and_then(|status| status.code())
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
    // Ask for the newest version so each session can negotiate down from it.
    let request = json!({"jsonrpc": "2.0", "id": INIT_ID, "method": "initialize", "params": {
        "protocolVersion": ProtocolVersion::LATEST.as_str(), "capabilities": {},
        "clientInfo": {"name": "fff-mcp-shared", "version": VERSION}}});
    let result = (|| {
        write_line(stdin, &request)?;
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
                let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
                write_line(stdin, &initialized)?;
                return Ok(result);
            }
        }
    })();
    let _ = done.send(());
    result
}

fn ensure_supervisor(dir: &Path, base_path: &Path, args: &[OsString]) -> io::Result<PathBuf> {
    let sock = dir.join("mux.sock");
    let _start = open_lock(&dir.join("start.lock"))?;
    _start.lock()?;
    if UnixStream::connect(&sock).is_ok() {
        return Ok(sock);
    }
    replace_stuck_supervisor(dir, Duration::from_secs(15))?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("supervisor.log"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(SUPERVISE_FLAG)
        .arg(dir)
        .args(args)
        .current_dir(base_path)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    for name in FLAG_ENVS {
        command.env_remove(name);
    }
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut supervisor = command.spawn()?;
    let deadline = Instant::now() + START_BUDGET;
    while Instant::now() < deadline {
        if UnixStream::connect(&sock).is_ok() {
            return Ok(sock);
        }
        if matches!(supervisor.try_wait(), Ok(Some(_))) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    // Settle the launch before releasing the start lock, so a retry cannot overlap it.
    let _ = supervisor.kill();
    let _ = supervisor.wait();
    Err(io::Error::other(format!(
        "shared server did not start (see {}/supervisor.log)",
        dir.display()
    )))
}

// A supervisor that holds owner.lock but does not accept connections is stuck. It is
// signalled only through the identity it published (pid and process start time), checked
// after the process is pinned with a pidfd, so a reused pid never receives the signal.
// Without pidfds (outside Linux) nothing is signalled and the caller serves locally.
fn replace_stuck_supervisor(dir: &Path, wait: Duration) -> io::Result<()> {
    let owner = open_lock(&dir.join("owner.lock"))?;
    let deadline = Instant::now() + wait;
    let mut signalled = false;
    while Instant::now() < deadline {
        if owner.try_lock().is_ok() {
            return owner.unlock();
        }
        if !signalled {
            signalled = published_identity(dir).is_some_and(|(pid, start)| terminate(pid, start));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other("a stuck shared server did not exit"))
}

fn published_identity(dir: &Path) -> Option<(i32, u64)> {
    let data: Value = serde_json::from_slice(&fs::read(dir.join("state.json")).ok()?).ok()?;
    let pid = i32::try_from(data.get("pid")?.as_i64()?).ok()?;
    Some((pid, data.get("start")?.as_u64()?))
}

// Start time of a process in clock ticks since boot (field 22 of /proc/<pid>/stat).
#[cfg(target_os = "linux")]
fn process_start(pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(not(target_os = "linux"))]
fn process_start(_pid: i32) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn terminate(pid: i32, start: u64) -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    if pid <= 1 {
        return false;
    }
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return false;
    }
    let pidfd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    // The pidfd now refers to one process; check that it is the one that published.
    process_start(pid) == Some(start)
        && unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                std::os::fd::AsRawFd::as_raw_fd(&pidfd),
                libc::SIGTERM,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        } == 0
}

#[cfg(not(target_os = "linux"))]
fn terminate(_pid: i32, _start: u64) -> bool {
    false
}

fn relay(up: UnixStream, mut down: UnixStream) {
    let closing = Arc::new(AtomicBool::new(false));
    let down_closing = closing.clone();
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
    let mut line = Vec::new();
    let mut stdin = io::stdin().lock();
    while stdin.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
        if !line.trim_ascii().is_empty() {
            if line.last() != Some(&b'\n') {
                line.push(b'\n');
            }
            if (&up).write_all(&line).is_err() {
                break;
            }
        }
        line.clear();
    }
    closing.store(true, Ordering::Relaxed);
    let _ = up.shutdown(std::net::Shutdown::Both);
}

fn supervisor_child_args() -> Vec<OsString> {
    without_supervise_flag(std::env::args_os().skip(1))
}

fn without_supervise_flag(raw: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut raw = raw.into_iter();
    while let Some(arg) = raw.next() {
        if arg == SUPERVISE_FLAG {
            raw.next();
        } else {
            args.push(arg);
        }
    }
    args
}

fn state_dir(args: &[OsString]) -> io::Result<PathBuf> {
    let mut hasher = DefaultHasher::new();
    (VERSION, args).hash(&mut hasher);
    let root = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir.join("fff-mcp"),
        _ => std::env::temp_dir().join(format!("fff-mcp-{}", unsafe { libc::getuid() })),
    };
    private_dir(&root)?;
    let dir = root.join(format!("{:016x}", hasher.finish()));
    private_dir(&dir)?;
    Ok(dir)
}

// The directory must be a real directory that only this user can enter.
fn private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = fs::symlink_metadata(path)?;
    let owned = meta.uid() == unsafe { libc::getuid() };
    if !meta.is_dir() || !owned || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a private directory owned by this user",
            path.display()
        )));
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn write_line(out: &mut impl Write, msg: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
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

    #[test]
    fn supervisor_drops_only_its_own_flag() {
        let raw = [SUPERVISE_FLAG, "/tmp/x", "/repo", "--no-update-check"].map(OsString::from);
        assert_eq!(without_supervise_flag(raw), ["/repo", "--no-update-check"]);
    }

    // Answers initialize, then either serves requests or, when the marker file exists,
    // reads the start of one request, stops reading, closes its output, marks that with
    // "<marker>.closed" and lingers for 5 s ignoring SIGTERM.
    const FAKE_CHILD: &str = r#"
IFS= read -r init
printf '%s\n' '{"jsonrpc":"2.0","id":"fff-shared-init","result":{"protocolVersion":"2025-06-18","capabilities":{}}}'
IFS= read -r initialized
if [ -e "$1" ]; then
  rm -f "$1"
  trap '' TERM
  head -c 64 >/dev/null
  exec 1>&-
  : > "$1.closed"
  sleep 5
  exit 0
fi
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] && printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[]}}\n' "$id"
done
"#;

    fn session(mux: &Arc<Mux>) -> (UnixStream, mpsc::Receiver<Value>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let serving = mux.clone();
        thread::spawn(move || serving.serve(theirs));
        let reader = ours.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(reader).lines().map_while(Result::ok) {
                if let Ok(msg) = serde_json::from_str(&line) {
                    let _ = tx.send(msg);
                }
            }
        });
        (ours, rx)
    }

    fn call(conn: &mut UnixStream, id: u64, query: &str) {
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "grep", "arguments": {"query": query}}});
        write_line(conn, &msg).unwrap();
    }

    #[test]
    fn a_dying_child_answers_each_request_once_and_blocks_no_session() {
        let tmp = tempfile::tempdir().unwrap();
        let stall = tmp.path().join("stall");
        fs::write(&stall, "").unwrap();
        let args = ["-c", FAKE_CHILD, "fake-fff"].map(OsString::from);
        let mut args = args.to_vec();
        args.push(stall.into());
        let mux = Arc::new(Mux::new(tmp.path().into(), "/bin/sh".into(), args));
        mux.start_child(&mut mux.lock()).unwrap();
        let ((mut one, one_replies), (mut two, two_replies)) = (session(&mux), session(&mux));

        // The child stops reading this request, so writing it blocks until the child is gone.
        call(&mut one, 7, &"x".repeat(1 << 20));
        let closed = tmp.path().join("stall.closed");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !closed.exists() {
            assert!(
                Instant::now() < deadline,
                "the child never closed its output"
            );
            thread::sleep(Duration::from_millis(20));
        }

        // The child closed its output but is still alive: other sessions carry on.
        let started = Instant::now();
        call(&mut two, 1, "y");
        let reply = two_replies.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(reply.get("result").is_some(), "{reply}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a request waited {:?} for the dying child",
            started.elapsed()
        );

        let first = one_replies.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first["id"], 7);
        assert_eq!(first["error"]["code"], -32603, "{first}");
        let second = one_replies.recv_timeout(Duration::from_secs(3));
        assert!(second.is_err(), "a second reply to one request: {second:?}");
        mux.stop_child();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stuck_supervisor_is_signalled_only_through_its_published_identity() {
        use std::os::unix::process::ExitStatusExt;
        let tmp = tempfile::tempdir().unwrap();
        // The test holds owner.lock, like a supervisor that stopped accepting connections.
        let held = open_lock(&tmp.path().join("owner.lock")).unwrap();
        held.lock().unwrap();
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = other.id() as i32;
        let start = process_start(pid).unwrap();
        let publish = |start: u64| {
            let data = json!({"pid": pid, "start": start}).to_string();
            fs::write(tmp.path().join("state.json"), data).unwrap();
        };

        // Same pid, other start time: another process now has that pid.
        publish(start + 1);
        assert!(replace_stuck_supervisor(tmp.path(), Duration::from_millis(300)).is_err());
        assert!(
            matches!(other.try_wait(), Ok(None)),
            "a process with a reused pid was signalled"
        );

        publish(start);
        assert!(replace_stuck_supervisor(tmp.path(), Duration::from_millis(300)).is_err());
        assert_eq!(other.wait().unwrap().signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn runtime_directory_must_be_private() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run");
        private_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&dir).is_err());
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        assert!(private_dir(&link).is_err());
    }
}
