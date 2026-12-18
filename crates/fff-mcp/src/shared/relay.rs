// The session side of shared mode: stdio to the supervisor socket. A relay outlives
// its supervisor: when the connection ends, requests still in flight are answered with
// an error, a supervisor is found or started again, and the session's initialize is
// replayed there, so the host keeps its tools without relaunching the server.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::{START_BUDGET, lock, rpc_error};

// Reconnects in a row without a single reply before the relay gives up.
const RECONNECTS: usize = 3;

struct Link {
    conn: UnixStream,
    // Requests sent upstream and not answered yet.
    pending: HashMap<String, Value>,
    // The session's initialize request, replayed to a new supervisor.
    init: Option<Vec<u8>>,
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
    }));
    let mut replies = first.replies;
    let closing = Arc::new(AtomicBool::new(false));
    {
        let (link, closing) = (link.clone(), closing.clone());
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
                        return;
                    }
                    line.clear();
                }
                if closing.load(Ordering::Relaxed) {
                    return;
                }
                // Held while reconnecting, so the session's next writes wait for the new link.
                let mut held = lock(&link);
                for (_, id) in held.pending.drain() {
                    let error = rpc_error(id, -32603, "the shared fff-mcp restarted; retry");
                    let _ = write_message(&mut output, &error);
                }
                failures += 1;
                let next = if failures > RECONNECTS {
                    Err(io::Error::other("no replies after reconnecting"))
                } else {
                    thread::sleep(Duration::from_millis(100 * failures as u64));
                    reconnect()
                        .and_then(|conn| replay(conn, held.init.as_deref()))
                        .and_then(Upstream::new)
                };
                match next {
                    Ok(up) => {
                        held.conn = up.conn;
                        replies = up.replies;
                    }
                    Err(e) => {
                        eprintln!("fff-mcp: lost the shared server: {e}");
                        std::process::exit(1);
                    }
                }
            }
        });
    }
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
        if !line.trim_ascii().is_empty() {
            if line.last() != Some(&b'\n') {
                line.push(b'\n');
            }
            let mut held = lock(&link);
            if let Some((id, method)) = request(&line) {
                if method == "initialize" {
                    held.init = Some(line.clone());
                }
                held.pending.insert(id.to_string(), id);
            } else if let Some(id) = cancelled(&line) {
                // The host gave up on it, so a reconnect must not answer it.
                held.pending.remove(&id.to_string());
            }
            // A failed write is settled by the reconnect, which answers pending requests.
            let _ = (&held.conn).write_all(&line);
        }
        line.clear();
    }
    closing.store(true, Ordering::Relaxed);
    let _ = lock(&link).conn.shutdown(std::net::Shutdown::Both);
}

fn request(line: &[u8]) -> Option<(Value, String)> {
    let msg: Value = serde_json::from_slice(line).ok()?;
    let method = msg.get("method")?.as_str()?.to_owned();
    Some((msg.get("id")?.clone(), method))
}

fn cancelled(line: &[u8]) -> Option<Value> {
    let msg: Value = serde_json::from_slice(line).ok()?;
    if msg.get("method")?.as_str()? != "notifications/cancelled" || msg.get("id").is_some() {
        return None;
    }
    msg.pointer("/params/requestId").cloned()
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
    let id = request(init).map(|(id, _)| id);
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
        send(
            &mut host,
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}),
        );
        assert_eq!(next(&first)["method"], "initialize");
        send(
            &mut first_server,
            json!({"jsonrpc": "2.0", "id": 0, "result": {}}),
        );
        assert_eq!(next(&replies)["id"], 0);
        send(
            &mut host,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {}}),
        );
        assert_eq!(next(&first)["id"], 1);

        // Request 3 is cancelled by the host, so only request 1 is still in flight.
        send(
            &mut host,
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {}}),
        );
        assert_eq!(next(&first)["id"], 3);
        send(
            &mut host,
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": 3}}),
        );
        assert_eq!(next(&first)["method"], "notifications/cancelled");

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
        send(
            &mut host,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {}}),
        );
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
}
