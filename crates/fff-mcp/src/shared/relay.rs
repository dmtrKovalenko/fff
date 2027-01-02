// The session side of shared mode: stdio to the supervisor socket. A relay outlives
// its supervisor: when the connection ends, requests still in flight are answered with
// an error, a supervisor is found or started again, and the session's initialize is
// replayed there, so the host keeps its tools without relaunching the server.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Inbound, START_BUDGET, inbound, lock, rpc_error};

// Reconnect attempts in a row without a single reply before the relay gives up. An
// attempt that fails and one that connects and then closes without a reply count alike.
const RECONNECTS: usize = 3;

// Input queued while reconnecting, in bytes. Past it the relay stops reading input until
// the new server is there, as the host's writes then wait.
const QUEUE_BYTES: usize = 1 << 20;

struct Link {
    conn: UnixStream,
    // Requests sent upstream and not answered yet.
    pending: HashMap<String, Value>,
    // The session's initialize request, replayed to a new supervisor.
    init: Option<Vec<u8>>,
    // Set while the reply thread finds a new supervisor. Input lines wait in `queued`
    // instead of the lock, so input and shutdown never wait for a reconnect.
    down: bool,
    queued: Vec<Vec<u8>>,
    queued_bytes: usize,
    // Bumped when a connection is lost, so a flush for an older one stops.
    epoch: u64,
}

// A supervisor connection whose reply reader is already set up, so a failure shows
// before the session's input is touched.
pub(super) struct Upstream {
    conn: UnixStream,
    replies: UnixStream,
}

impl Upstream {
    pub(super) fn new(conn: UnixStream) -> io::Result<Self> {
        Ok(Self {
            replies: conn.try_clone()?,
            conn,
        })
    }
}

pub(super) fn relay<R, W, F>(first: Upstream, mut reconnect: F, mut input: R, output: W)
where
    R: BufRead,
    W: Write + Send + 'static,
    F: FnMut() -> io::Result<UnixStream> + Send + 'static,
{
    let link = Arc::new(Mutex::new(Link {
        conn: first.conn,
        pending: HashMap::new(),
        init: None,
        down: false,
        queued: Vec::new(),
        queued_bytes: 0,
        epoch: 0,
    }));
    // Signalled when the queue shrinks, the link comes back or the relay is closing.
    let moved = Arc::new(Condvar::new());
    let mut replies = first.replies;
    let closing = Arc::new(AtomicBool::new(false));
    {
        let (link, closing, moved) = (link.clone(), closing.clone(), moved.clone());
        let mut output = output;
        thread::spawn(move || {
            let mut failures = 0;
            loop {
                let mut reader = BufReader::new(replies);
                let mut line = Vec::new();
                while reader.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
                    if let Some(id) = response_id(&line) {
                        lock(&link).pending.remove(&id.to_string());
                        failures = 0;
                    }
                    if output
                        .write_all(&line)
                        .and_then(|_| output.flush())
                        .is_err()
                    {
                        // The host cannot hear replies any more, so input stops too.
                        closing.store(true, Ordering::Relaxed);
                        moved.notify_all();
                        return;
                    }
                    line.clear();
                }
                if closing.load(Ordering::Relaxed) {
                    return;
                }
                let (init, lost, epoch) = {
                    let mut held = lock(&link);
                    held.down = true;
                    held.epoch += 1;
                    let lost: Vec<_> = held.pending.drain().map(|(_, id)| id).collect();
                    (held.init.clone(), lost, held.epoch)
                };
                for id in lost {
                    let error = rpc_error(id, -32603, "the shared fff-mcp restarted; retry");
                    if write_message(&mut output, &error).is_err() {
                        closing.store(true, Ordering::Relaxed);
                        moved.notify_all();
                        return;
                    }
                }
                // The new connection is used only once its initialize is replayed and its
                // reply reader is set up.
                let up = loop {
                    // A host that has gone needs no server.
                    if closing.load(Ordering::Relaxed) {
                        return;
                    }
                    failures += 1;
                    if failures > RECONNECTS {
                        eprintln!("fff-mcp: lost the shared server after {RECONNECTS} attempts");
                        std::process::exit(1);
                    }
                    thread::sleep(Duration::from_millis(100 * failures as u64));
                    let next = reconnect()
                        .and_then(|conn| replay(conn, init.as_deref()))
                        .and_then(Upstream::new);
                    match next {
                        Ok(up) => break up,
                        Err(e) => eprintln!("fff-mcp: could not reach the shared server: {e}"),
                    }
                };
                // The replayed initialize was answered, so this server works.
                if init.is_some() {
                    failures = 0;
                }
                // The queue goes out on its own thread while this one reads the replies,
                // so a server that answers as it reads never waits for us.
                let (link, closing, moved) = (link.clone(), closing.clone(), moved.clone());
                thread::spawn(move || flush(&link, &moved, &closing, up.conn, epoch));
                replies = up.replies;
            }
        });
    }
    let mut line = Vec::new();
    // Every line goes on: the server skips or answers it the way the child would.
    while input.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
        if closing.load(Ordering::Relaxed) {
            break;
        }
        if line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
        let mut held = lock(&link);
        // A full queue stops input until the new server is there; one line always fits.
        while held.down
            && !held.queued.is_empty()
            && held.queued_bytes + line.len() > QUEUE_BYTES
            && !closing.load(Ordering::Relaxed)
        {
            held = moved.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        if closing.load(Ordering::Relaxed) {
            break;
        }
        match inbound(&line) {
            Inbound::Request { initialize } => {
                if initialize {
                    held.init = Some(line.clone());
                }
                if let Some(id) = field(&line, "/id") {
                    held.pending.insert(id.to_string(), id);
                }
            }
            // The host gave up on it, so a reconnect must not answer it.
            Inbound::Cancel => {
                if let Some(id) = field(&line, "/params/requestId") {
                    held.pending.remove(&id.to_string());
                }
            }
            _ => {}
        }
        // A failed write is settled by the reconnect, which answers pending requests.
        if held.down {
            held.queued_bytes += line.len();
            held.queued.push(line.clone());
        } else {
            let _ = (&held.conn).write_all(&line);
        }
        drop(held);
        line.clear();
    }
    closing.store(true, Ordering::Relaxed);
    let _ = lock(&link).conn.shutdown(std::net::Shutdown::Both);
}

// Writes the lines queued while the link was down to the new connection, in the order the
// host sent them, then installs it. Lines queued meanwhile go in the next round. A flush
// for a connection already lost again stops; its lines are settled by that reconnect.
fn flush(link: &Mutex<Link>, moved: &Condvar, closing: &AtomicBool, conn: UnixStream, epoch: u64) {
    loop {
        let mut held = lock(link);
        if held.epoch != epoch || closing.load(Ordering::Relaxed) {
            return;
        }
        if held.queued.is_empty() {
            held.conn = conn;
            held.down = false;
            drop(held);
            moved.notify_all();
            return;
        }
        let batch = std::mem::take(&mut held.queued);
        held.queued_bytes = 0;
        drop(held);
        moved.notify_all();
        for line in batch {
            let _ = (&conn).write_all(&line);
        }
    }
}

// Only lines the server reads as a request or a cancellation are tracked (see inbound).
fn field(line: &[u8], pointer: &str) -> Option<Value> {
    let line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
    let msg: Value = serde_json::from_slice(line).ok()?;
    msg.pointer(pointer).cloned()
}

fn response_id(line: &[u8]) -> Option<Value> {
    let msg: Value = serde_json::from_slice(line).ok()?;
    if msg.get("method").is_some() {
        return None;
    }
    msg.get("id").cloned()
}

// Sends the session's initialize to a new supervisor and consumes its reply. Reads one
// byte at a time so nothing after the reply is taken from the stream.
fn replay(mut conn: UnixStream, init: Option<&[u8]>) -> io::Result<UnixStream> {
    let Some(init) = init else {
        return Ok(conn);
    };
    let id = field(init, "/id");
    conn.write_all(init)?;
    conn.set_read_timeout(Some(START_BUDGET))?;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if conn.read(&mut byte)? == 0 {
            return Err(io::Error::other(
                "the new shared server closed during initialize",
            ));
        }
        line.push(byte[0]);
        if byte[0] != b'\n' {
            continue;
        }
        if response_id(&line).is_some_and(|reply| Some(reply) == id) {
            break;
        }
        line.clear();
    }
    conn.set_read_timeout(None)?;
    write_message(
        &mut conn,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )?;
    Ok(conn)
}

fn write_message(out: &mut impl Write, msg: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    fn lines(stream: UnixStream) -> mpsc::Receiver<Value> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if let Ok(msg) = serde_json::from_str(&line) {
                    let _ = tx.send(msg);
                }
            }
        });
        rx
    }

    fn send(stream: &mut UnixStream, msg: Value) {
        write_message(stream, &msg).unwrap();
    }

    fn next(rx: &mpsc::Receiver<Value>) -> Value {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn initialize(id: u64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}})
    }

    fn tool_call(id: u64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "grep", "arguments": {}}})
    }

    #[test]
    fn a_session_survives_its_supervisor() {
        let (relay_side, first_server) = UnixStream::pair().unwrap();
        let (second_side, second_server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let (host_output, host_view) = UnixStream::pair().unwrap();
        let mut spare = Some(second_side);
        let reconnect = move || {
            spare
                .take()
                .ok_or_else(|| io::Error::other("no supervisor"))
        };
        thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        let replies = lines(host_view);

        let first = lines(first_server.try_clone().unwrap());
        let mut first_server = first_server;
        send(&mut host, initialize(0));
        assert_eq!(next(&first)["method"], "initialize");
        send(
            &mut first_server,
            json!({"jsonrpc": "2.0", "id": 0, "result": {}}),
        );
        assert_eq!(next(&replies)["id"], 0);
        send(&mut host, tool_call(1));
        assert_eq!(next(&first)["id"], 1);

        // Request 3 is cancelled by the host, so only request 1 is still in flight.
        send(&mut host, tool_call(3));
        assert_eq!(next(&first)["id"], 3);
        send(
            &mut host,
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": 3}}),
        );
        assert_eq!(next(&first)["method"], "notifications/cancelled");
        // Neither is a cancellation the server acts on: one lacks "jsonrpc": "2.0", the
        // other has a reason that is not a string. Request 1 stays in flight.
        let unversioned = json!({"method": "notifications/cancelled", "params": {"requestId": 1}});
        send(&mut host, unversioned);
        assert!(next(&first).get("jsonrpc").is_none());
        let unknown = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": 1, "reason": 5}});
        send(&mut host, unknown);
        assert_eq!(next(&first)["params"]["reason"], 5);

        // The supervisor goes away with request 1 in flight.
        first_server.shutdown(std::net::Shutdown::Both).unwrap();
        let failed = next(&replies);
        assert_eq!(
            (failed["id"].clone(), failed["error"]["code"].clone()),
            (json!(1), json!(-32603))
        );

        // The new supervisor sees the session's initialize, then its next request.
        let second = lines(second_server.try_clone().unwrap());
        let mut second_server = second_server;
        assert_eq!(next(&second)["method"], "initialize");
        send(
            &mut second_server,
            json!({"jsonrpc": "2.0", "id": 0, "result": {}}),
        );
        assert_eq!(next(&second)["method"], "notifications/initialized");
        send(&mut host, tool_call(2));
        assert_eq!(next(&second)["id"], 2);
        send(
            &mut second_server,
            json!({"jsonrpc": "2.0", "id": 2, "result": {"ok": true}}),
        );
        assert_eq!(next(&replies)["result"]["ok"], true);
        assert!(
            replies.recv_timeout(Duration::from_millis(300)).is_err(),
            "the replayed initialize reply leaked to the host"
        );
    }

    #[test]
    fn a_failed_reconnect_is_retried() {
        let (relay_side, first_server) = UnixStream::pair().unwrap();
        let (second_side, second_server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let (host_output, host_view) = UnixStream::pair().unwrap();
        // The first attempt finds no supervisor, as while the old one is still stopping.
        let mut attempts = vec![Ok(second_side), Err(io::Error::other("no supervisor yet"))];
        let reconnect = move || {
            attempts
                .pop()
                .unwrap_or_else(|| Err(io::Error::other("no supervisor")))
        };
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        let replies = lines(host_view);
        let first = lines(first_server.try_clone().unwrap());
        let mut first_server = first_server;
        send(&mut host, initialize(0));
        assert_eq!(next(&first)["method"], "initialize");
        send(
            &mut first_server,
            json!({"jsonrpc": "2.0", "id": 0, "result": {}}),
        );
        assert_eq!(next(&replies)["id"], 0);
        first_server.shutdown(std::net::Shutdown::Both).unwrap();

        let second = lines(second_server.try_clone().unwrap());
        let mut second_server = second_server;
        assert_eq!(next(&second)["method"], "initialize");
        send(
            &mut second_server,
            json!({"jsonrpc": "2.0", "id": 0, "result": {}}),
        );
        assert_eq!(next(&second)["method"], "notifications/initialized");
        send(&mut host, tool_call(5));
        assert_eq!(next(&second)["id"], 5);
        // The host goes first, so the relay stops without reconnecting.
        drop(host);
        relayed.join().unwrap();
    }

    #[test]
    fn lines_go_to_the_server_as_the_host_sent_them() {
        let (relay_side, server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let (host_output, _host_view) = UnixStream::pair().unwrap();
        let reconnect = || Err(io::Error::other("no supervisor"));
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        // Local mode answers a line of blanks with a parse error, so the server must see it.
        host.write_all(b" \t\r\n").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (mut seen, mut server) = (String::new(), BufReader::new(server));
        server.read_line(&mut seen).unwrap();
        assert_eq!(seen, " \t\r\n");
        // The host goes first, so the relay stops without reconnecting.
        drop(host);
        relayed.join().unwrap();
    }

    #[test]
    fn an_idle_session_outlives_more_supervisors_than_the_retry_budget() {
        let (relay_side, first_server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let (host_output, host_view) = UnixStream::pair().unwrap();
        let pairs: Vec<_> = (0..=RECONNECTS + 1)
            .map(|_| UnixStream::pair().unwrap())
            .collect();
        let (mut sides, servers): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
        sides.reverse();
        let reconnect = move || (sides.pop()).ok_or_else(|| io::Error::other("no supervisor"));
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        let replies = lines(host_view);
        let first = lines(first_server.try_clone().unwrap());
        let mut first_server = first_server;
        send(&mut host, initialize(0));
        assert_eq!(next(&first)["method"], "initialize");
        send(
            &mut first_server,
            json!({"jsonrpc": "2.0", "id": 0, "result": {}}),
        );
        assert_eq!(next(&replies)["id"], 0);
        first_server.shutdown(std::net::Shutdown::Both).unwrap();

        // Each new supervisor answers the replayed initialize and then goes away while
        // the host sends nothing.
        let last = servers.len() - 1;
        for (n, mut server) in servers.into_iter().enumerate() {
            let seen = lines(server.try_clone().unwrap());
            assert_eq!(next(&seen)["method"], "initialize", "supervisor {n}");
            send(
                &mut server,
                json!({"jsonrpc": "2.0", "id": 0, "result": {}}),
            );
            assert_eq!(next(&seen)["method"], "notifications/initialized");
            if n < last {
                server.shutdown(std::net::Shutdown::Both).unwrap();
                continue;
            }
            send(&mut host, tool_call(9));
            assert_eq!(next(&seen)["id"], 9);
        }
        // The host goes first, so the relay stops without reconnecting.
        drop(host);
        relayed.join().unwrap();
    }

    // A Write whose every write fails, as a host that closed its end of stdout.
    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn joined_within(handle: thread::JoinHandle<()>, limit: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = handle.join();
            let _ = tx.send(());
        });
        rx.recv_timeout(limit).is_ok()
    }

    #[test]
    fn input_stops_once_the_host_output_is_gone() {
        let (relay_side, mut server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let reconnect = || Err(io::Error::other("no supervisor"));
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                Closed,
            )
        });
        // The reply cannot reach the host, so the session is over.
        send(
            &mut server,
            json!({"jsonrpc": "2.0", "method": "notifications/progress"}),
        );
        // Each line wakes the input loop until it sees the failure; once the relay has
        // gone, the write fails, which is fine.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !relayed.is_finished() {
            assert!(
                Instant::now() < deadline,
                "the relay kept reading input after the host output failed"
            );
            let _ = write_message(&mut host, &tool_call(1));
            thread::sleep(Duration::from_millis(50));
        }
        relayed.join().unwrap();
    }

    // A reconnect that reports when it starts, which is after the link is marked down,
    // and then waits until it is let go.
    fn held_reconnect(
        side: UnixStream,
    ) -> (
        impl FnMut() -> io::Result<UnixStream> + Send + 'static,
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
    ) {
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let mut spare = Some(side);
        let reconnect = move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            spare
                .take()
                .ok_or_else(|| io::Error::other("no supervisor"))
        };
        (reconnect, started, release)
    }

    #[test]
    fn input_and_shutdown_do_not_wait_for_a_reconnect() {
        let (relay_side, first_server) = UnixStream::pair().unwrap();
        let (second_side, _second_server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let (host_output, _host_view) = UnixStream::pair().unwrap();
        let (reconnect, started, _release) = held_reconnect(second_side);
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        first_server.shutdown(std::net::Shutdown::Both).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        // The reconnect is under way; the host sends a request and then goes.
        send(&mut host, tool_call(4));
        drop(host);
        assert!(
            joined_within(relayed, Duration::from_secs(2)),
            "the relay waited for the reconnect to stop"
        );
    }

    #[test]
    fn a_request_sent_during_a_reconnect_reaches_the_new_server() {
        let (relay_side, first_server) = UnixStream::pair().unwrap();
        let (second_side, second_server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let (host_output, _host_view) = UnixStream::pair().unwrap();
        let (reconnect, started, release) = held_reconnect(second_side);
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        first_server.shutdown(std::net::Shutdown::Both).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        send(&mut host, tool_call(4));
        release.send(()).unwrap();
        let second = lines(second_server.try_clone().unwrap());
        assert_eq!(next(&second)["id"], 4);
        drop(host);
        relayed.join().unwrap();
    }

    #[test]
    fn a_large_queued_burst_reaches_a_server_that_answers_as_it_reads() {
        let (relay_side, first_server) = UnixStream::pair().unwrap();
        let (second_side, second_server) = UnixStream::pair().unwrap();
        let (mut host, host_input) = UnixStream::pair().unwrap();
        let (host_output, host_view) = UnixStream::pair().unwrap();
        let (reconnect, started, release) = held_reconnect(second_side);
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        first_server.shutdown(std::net::Shutdown::Both).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        const BURST: u64 = 200;
        // About 800 KB: under QUEUE_BYTES, but more than the socket holds while the
        // server is not reading.
        for id in 0..BURST {
            send(
                &mut host,
                json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": "grep", "arguments": {"pad": "y".repeat(4000)}}}),
            );
        }
        // The new server answers each request with a large reply before it reads on, so
        // it stops reading once nobody reads its replies.
        thread::spawn(move || {
            let mut writer = second_server.try_clone().unwrap();
            for line in BufReader::new(second_server).lines().map_while(Result::ok) {
                let id = serde_json::from_str::<Value>(&line).unwrap()["id"].clone();
                let reply =
                    json!({"jsonrpc": "2.0", "id": id, "result": {"pad": "x".repeat(64 * 1024)}});
                if write_message(&mut writer, &reply).is_err() {
                    break;
                }
            }
        });
        let replies = lines(host_view);
        release.send(()).unwrap();
        for _ in 0..BURST {
            let reply = replies
                .recv_timeout(Duration::from_secs(10))
                .expect("the queued burst stalled");
            assert!(reply.get("result").is_some(), "{reply}");
        }
        drop(host);
        relayed.join().unwrap();
    }

    #[test]
    fn queued_input_is_bounded_while_reconnecting() {
        let (relay_side, first_server) = UnixStream::pair().unwrap();
        let (second_side, second_server) = UnixStream::pair().unwrap();
        let (host, host_input) = UnixStream::pair().unwrap();
        let (host_output, _host_view) = UnixStream::pair().unwrap();
        let (reconnect, started, release) = held_reconnect(second_side);
        let relayed = thread::spawn(move || {
            relay(
                Upstream::new(relay_side).unwrap(),
                reconnect,
                BufReader::new(host_input),
                host_output,
            )
        });
        first_server.shutdown(std::net::Shutdown::Both).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        // Three times the queue limit: the relay stops reading once its queue is full,
        // so the host's writes wait until the new server is there.
        let line = format!("{}\n", " ".repeat(1023));
        let count = 3 * QUEUE_BYTES / line.len();
        let writer = thread::spawn(move || {
            let mut host = host;
            for _ in 0..count {
                host.write_all(line.as_bytes()).unwrap();
            }
            host
        });
        thread::sleep(Duration::from_millis(500));
        assert!(
            !writer.is_finished(),
            "the relay queued input without bound"
        );
        let seen = thread::spawn(move || BufReader::new(second_server).lines().take(count).count());
        release.send(()).unwrap();
        let host = writer.join().unwrap();
        assert_eq!(seen.join().unwrap(), count);
        drop(host);
        relayed.join().unwrap();
    }
}
