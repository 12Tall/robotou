//! One language-server connection: a writer thread that drains outgoing messages, a reader thread
//! that parses incoming ones, and (for real servers) a stderr thread that forwards the log to
//! tracing. The client answers the few server-to-client requests that need no UI itself, and
//! forwards everything else to the manager through a shared channel.

use std::collections::HashMap;
#[cfg(any(test, feature = "testing"))]
use std::io;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(any(test, feature = "testing"))]
use std::path::Path;
#[cfg(any(test, feature = "testing"))]
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::t;
use robotou_core::LspCall;
use serde_json::{json, Value};

use crate::framing;

/// Identifies a client among the manager's clients.
pub type ClientId = u64;

/// An error object from a server response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    /// The JSON-RPC error code.
    pub code: i64,
    /// The message.
    pub message: String,
}

/// What the client forwards to the manager.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// Answer to a request this client sent.
    Response {
        /// The id the client assigned.
        id: i64,
        /// The result, or the error.
        result: Result<Value, RpcError>,
    },
    /// A notification from the server.
    Notification {
        /// Method name.
        method: String,
        /// Parameters, `Null` when absent.
        params: Value,
    },
    /// A request from the server that the client did not answer itself, or that the manager
    /// should know about (`workspace/applyEdit` is answered and also forwarded).
    Request {
        /// The server's id, passed back unchanged.
        id: Value,
        /// Method name.
        method: String,
        /// Parameters, `Null` when absent.
        params: Value,
    },
    /// The server's output ended: it exited or crashed.
    Closed {
        /// Why, for the status line.
        reason: String,
    },
}

/// What a request was for, so its response can be interpreted.
#[derive(Debug, Clone, PartialEq)]
pub enum PendingKind {
    /// A request made for an editor call.
    Call(LspCall),
    /// The `initialize` request.
    Initialize,
    /// The `shutdown` request.
    Shutdown,
}

/// A connection to one language server.
pub struct Client {
    id: ClientId,
    outgoing: Option<Sender<Value>>,
    next_id: i64,
    pending: HashMap<i64, PendingKind>,
    child: Option<Box<dyn crate::process::Process>>,
}

impl Client {
    /// Starts a server process as a child in `cwd`, for tests. On Windows a missing program is retried as `<name>.cmd`,
    /// which is how npm installs servers such as typescript-language-server.
    #[cfg(any(test, feature = "testing"))]
    pub fn spawn(
        id: ClientId,
        argv: &[String],
        cwd: &Path,
        events: Sender<(ClientId, Incoming)>,
    ) -> io::Result<Client> {
        Client::spawn_mapped(id, argv, cwd, events, None)
    }

    /// [`Client::spawn`] for a server that sees the project under other paths (on a remote host,
    /// behind `ssh`): every message is rewritten by `map` on its way out and back.
    #[cfg(any(test, feature = "testing"))]
    pub fn spawn_mapped(
        id: ClientId,
        argv: &[String],
        cwd: &Path,
        events: Sender<(ClientId, Incoming)>,
        map: Option<std::sync::Arc<crate::remote::UriMap>>,
    ) -> io::Result<Client> {
        let started = crate::process::start_local(argv, cwd)?;
        Ok(Client::over(id, started, &argv[0], events, map))
    }

    /// A client of the server `started` (here or on a host); `program` names it in the log.
    pub fn over(
        id: ClientId,
        started: crate::process::Started,
        program: &str,
        events: Sender<(ClientId, Incoming)>,
        map: Option<std::sync::Arc<crate::remote::UriMap>>,
    ) -> Client {
        let crate::process::Started {
            stdout,
            stdin,
            stderr,
            process,
        } = started;
        // What the server writes to stderr goes to the log, and its last lines to the status
        // when it stops: a missing runtime or a crash says so.
        let tail = stderr.map(|stderr| {
            let tail = StderrTail::default();
            let (done, ended) = channel();
            let program = program.to_string();
            let kept = tail.clone();
            thread::spawn(move || {
                forward_stderr(&program, stderr, &kept);
                let _ = done.send(());
            });
            (tail, ended)
        });
        let mut client = Client::from_io_inner(id, stdout, stdin, events, map, tail);
        client.child = Some(process);
        client
    }

    /// A client over any reader and writer, without a process. Used by tests and by callers that
    /// bring their own transport.
    pub fn from_io(
        id: ClientId,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        events: Sender<(ClientId, Incoming)>,
    ) -> Client {
        Client::from_io_mapped(id, reader, writer, events, None)
    }

    /// [`Client::from_io`] with messages rewritten by `map` (a server that sees the project under other paths).
    pub fn from_io_mapped(
        id: ClientId,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        events: Sender<(ClientId, Incoming)>,
        map: Option<std::sync::Arc<crate::remote::UriMap>>,
    ) -> Client {
        Client::from_io_inner(id, reader, writer, events, map, None)
    }

    fn from_io_inner(
        id: ClientId,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        events: Sender<(ClientId, Incoming)>,
        map: Option<std::sync::Arc<crate::remote::UriMap>>,
        tail: Option<(StderrTail, Receiver<()>)>,
    ) -> Client {
        let (outgoing, outgoing_rx) = channel::<Value>();
        let out_map = map.clone();
        thread::spawn(move || write_loop(outgoing_rx, writer, out_map));
        let replies = outgoing.clone();
        thread::spawn(move || read_loop(id, reader, &replies, &events, map, tail));
        Client {
            id,
            outgoing: Some(outgoing),
            next_id: 1,
            pending: HashMap::new(),
            child: None,
        }
    }

    /// The id the manager knows this client by.
    pub fn id(&self) -> ClientId {
        self.id
    }

    /// Sends a notification. False when the writer has stopped.
    pub fn notify(&self, method: &str, params: Value) -> bool {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// Sends a request and remembers what it was for. Returns its id, or `None` when the writer
    /// has stopped.
    pub fn request(&mut self, method: &str, params: Value, pending: PendingKind) -> Option<i64> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if !self.send(message) {
            return None;
        }
        self.pending.insert(id, pending);
        Some(id)
    }

    /// Removes and returns what the request with this id was for.
    pub fn take_pending(&mut self, id: i64) -> Option<PendingKind> {
        self.pending.remove(&id)
    }

    /// Number of requests waiting for an answer.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Whether the process stream has ended, before its reader's notice is handled.
    pub(crate) fn ended(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| child.ended().unwrap_or(true))
    }

    /// Shuts the server down: `shutdown` and `exit`, then waits up to `grace` for the process to
    /// end, and kills it if it does not.
    pub fn stop(mut self, grace: Duration) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "shutdown", "params": null}));
        self.notify("exit", Value::Null);
        // Dropping the sender lets the writer thread finish after the queued messages.
        self.outgoing = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        let started = Instant::now();
        loop {
            match child.ended() {
                Ok(true) => return,
                Ok(false) if started.elapsed() < grace => thread::sleep(Duration::from_millis(20)),
                _ => break,
            }
        }
        child.kill();
    }

    fn send(&self, message: Value) -> bool {
        self.outgoing
            .as_ref()
            .is_some_and(|tx| tx.send(message).is_ok())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            child.kill();
        }
    }
}

/// Spawns `argv[0]` with `argv[1..]` as arguments, in `cwd`, with all three standard streams
/// piped.
#[cfg(any(test, feature = "testing"))]
pub fn spawn_process(argv: &[String], cwd: &Path) -> io::Result<Child> {
    let Some(program) = argv.first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty server command",
        ));
    };
    let attempt = |name: &str| {
        Command::new(name)
            .args(&argv[1..])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    match attempt(program) {
        Err(err) if cfg!(windows) && err.kind() == io::ErrorKind::NotFound => {
            attempt(&format!("{program}.cmd")).map_err(|_| err)
        }
        other => other,
    }
}

fn write_loop(
    messages: Receiver<Value>,
    mut writer: Box<dyn Write + Send>,
    map: Option<std::sync::Arc<crate::remote::UriMap>>,
) {
    for message in messages {
        let message = match &map {
            Some(map) => map.to_remote(message),
            None => message,
        };
        if framing::write_message(&mut writer, &message).is_err() {
            break;
        }
    }
}

/// The last lines a server wrote to stderr, for the status when it stops.
#[derive(Clone, Default)]
struct StderrTail(std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>);

impl StderrTail {
    /// Lines kept, and characters kept of each.
    const LINES: usize = 6;
    const WIDTH: usize = 200;

    fn push(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let mut kept: String = line.chars().take(Self::WIDTH).collect();
        if kept.len() < line.len() {
            kept.push('…');
        }
        let mut lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if lines.len() == Self::LINES {
            lines.pop_front();
        }
        lines.push_back(kept);
    }

    fn text(&self) -> String {
        let lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        lines.iter().cloned().collect::<Vec<_>>().join(" │ ")
    }
}

fn forward_stderr(program: &str, stderr: impl Read, tail: &StderrTail) {
    // Lossy: a server's message in another encoding still shows.
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&line);
                tracing::debug!(server = program, "{}", text.trim_end());
                tail.push(&text);
            }
        }
    }
}

fn read_loop(
    id: ClientId,
    reader: Box<dyn Read + Send>,
    replies: &Sender<Value>,
    events: &Sender<(ClientId, Incoming)>,
    map: Option<std::sync::Arc<crate::remote::UriMap>>,
    tail: Option<(StderrTail, Receiver<()>)>,
) {
    let mut reader = BufReader::new(reader);
    let reason = loop {
        match framing::read_message(&mut reader) {
            Ok(Some(message)) => {
                let message = match &map {
                    Some(map) => map.to_local(message),
                    None => message,
                };
                if !dispatch(id, message, replies, events) {
                    return;
                }
            }
            Ok(None) => break t!("the server closed its output"),
            Err(err) => break t!("could not read from the server: {err}", err),
        }
    };
    // Its last words, once its stderr has ended too (a host's may come a moment later).
    let reason = match tail {
        Some((tail, ended)) => {
            let _ = ended.recv_timeout(std::time::Duration::from_millis(500));
            match tail.text() {
                said if said.is_empty() => reason,
                said => format!("{reason}: {said}"),
            }
        }
        None => reason,
    };
    let _ = events.send((id, Incoming::Closed { reason }));
}

/// Routes one message. Returns false when the manager has gone and the reader should stop.
fn dispatch(
    id: ClientId,
    message: Value,
    replies: &Sender<Value>,
    events: &Sender<(ClientId, Incoming)>,
) -> bool {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match (method, message.get("id").cloned()) {
        (Some(method), Some(request_id)) => {
            match answer_server_request(&method, &params) {
                Ok(result) => {
                    let _ =
                        replies.send(json!({"jsonrpc": "2.0", "id": request_id, "result": result}));
                }
                Err(error) => {
                    let _ = replies.send(json!({
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": error.code, "message": error.message},
                    }));
                }
            }
            events
                .send((
                    id,
                    Incoming::Request {
                        id: request_id,
                        method,
                        params,
                    },
                ))
                .is_ok()
        }
        (Some(method), None) => events
            .send((id, Incoming::Notification { method, params }))
            .is_ok(),
        (None, Some(response_id)) => {
            let Some(number) = response_id.as_i64() else {
                tracing::debug!("response with unexpected id {response_id}");
                return true;
            };
            let result = match message.get("error") {
                Some(error) => Err(RpcError {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_string(),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            events
                .send((id, Incoming::Response { id: number, result }))
                .is_ok()
        }
        (None, None) => true,
    }
}

/// The answers to server requests that need no user interface.
fn answer_server_request(method: &str, params: &Value) -> Result<Value, RpcError> {
    match method {
        // One null per requested item: the server gets no settings, and falls back to defaults.
        "workspace/configuration" => {
            let items = params
                .get("items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok(Value::Array(vec![Value::Null; items]))
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create" => Ok(Value::Null),
        // Edits are applied by the editor, which the manager tells about the edit. Reporting
        // success here lets the server carry on.
        "workspace/applyEdit" => Ok(json!({"applied": true})),
        _ => Err(RpcError {
            code: -32601,
            message: format!("method not supported by robotou: {method}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::RecvTimeoutError;

    use super::*;
    use crate::testpipe::pipe_pair;

    fn next(events: &Receiver<(ClientId, Incoming)>) -> Incoming {
        match events.recv_timeout(Duration::from_secs(5)) {
            Ok((_, incoming)) => incoming,
            Err(RecvTimeoutError::Timeout) => panic!("timed out waiting for an event"),
            Err(RecvTimeoutError::Disconnected) => panic!("events closed"),
        }
    }

    #[test]
    fn requests_get_ids_and_responses_match_pending() {
        let ((client_r, client_w), (server_r, server_w)) = pipe_pair();
        let (events_tx, events) = channel();
        let mut client = Client::from_io(1, client_r, client_w, events_tx);
        let id = client
            .request("initialize", json!({}), PendingKind::Initialize)
            .unwrap();
        assert_eq!(id, 1);
        let mut server_in = BufReader::new(server_r);
        let sent = framing::read_message(&mut server_in).unwrap().unwrap();
        assert_eq!(sent["method"], "initialize");
        let mut server_out = server_w;
        framing::write_message(
            &mut server_out,
            &json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}}),
        )
        .unwrap();
        match next(&events) {
            Incoming::Response { id, result } => {
                assert_eq!(id, 1);
                assert!(result.is_ok());
                assert_eq!(client.take_pending(id), Some(PendingKind::Initialize));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(client.pending_count(), 0);
    }

    #[test]
    fn error_responses_and_notifications_are_forwarded() {
        let ((client_r, client_w), (_server_r, server_w)) = pipe_pair();
        let (events_tx, events) = channel();
        let _client = Client::from_io(4, client_r, client_w, events_tx);
        let mut server_out = server_w;
        framing::write_message(
            &mut server_out,
            &json!({"jsonrpc": "2.0", "id": 9, "error": {"code": -32801, "message": "content modified"}}),
        )
        .unwrap();
        framing::write_message(
            &mut server_out,
            &json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///x"}}),
        )
        .unwrap();
        match next(&events) {
            Incoming::Response {
                id: 9,
                result: Err(err),
            } => {
                assert_eq!(err.code, -32801);
                assert_eq!(err.message, "content modified");
            }
            other => panic!("unexpected {other:?}"),
        }
        match next(&events) {
            Incoming::Notification { method, params } => {
                assert_eq!(method, "textDocument/publishDiagnostics");
                assert_eq!(params["uri"], "file:///x");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn server_requests_are_answered_and_forwarded() {
        let ((client_r, client_w), (server_r, server_w)) = pipe_pair();
        let (events_tx, events) = channel();
        let _client = Client::from_io(2, client_r, client_w, events_tx);
        let mut server_in = BufReader::new(server_r);
        let mut server_out = server_w;

        let requests = [
            (
                "workspace/configuration",
                json!({"items": [{"section": "a"}, {"section": "b"}]}),
                json!([null, null]),
            ),
            ("client/registerCapability", json!({}), Value::Null),
            ("window/workDoneProgress/create", json!({}), Value::Null),
            (
                "workspace/applyEdit",
                json!({"edit": {}}),
                json!({"applied": true}),
            ),
        ];
        for (index, (method, params, expected)) in requests.iter().enumerate() {
            framing::write_message(
                &mut server_out,
                &json!({"jsonrpc": "2.0", "id": format!("s{index}"), "method": method, "params": params}),
            )
            .unwrap();
            let reply = framing::read_message(&mut server_in).unwrap().unwrap();
            assert_eq!(reply["id"], format!("s{index}"));
            assert_eq!(reply["result"], *expected, "for {method}");
            match next(&events) {
                Incoming::Request { method: got, .. } => assert_eq!(&got, method),
                other => panic!("unexpected {other:?}"),
            }
        }

        framing::write_message(
            &mut server_out,
            &json!({"jsonrpc": "2.0", "id": 77, "method": "window/showDocument", "params": {}}),
        )
        .unwrap();
        let reply = framing::read_message(&mut server_in).unwrap().unwrap();
        assert_eq!(reply["error"]["code"], -32601);
        assert!(matches!(next(&events), Incoming::Request { .. }));
    }

    /// A server that cannot start (here: its runtime is missing) and exits says why in the
    /// reason, from the last lines of its stderr; long lines are cut.
    #[cfg(unix)]
    #[test]
    fn a_server_that_exits_reports_the_end_of_its_stderr() {
        let (events_tx, events) = channel();
        let script = format!(
            "echo starting >&2; echo '{long}' >&2; \
             echo '/usr/bin/env: node: No such file or directory' >&2; exit 127",
            long = "x".repeat(500)
        );
        let argv = ["sh".to_string(), "-c".to_string(), script];
        let _client = Client::spawn(4, &argv, Path::new("."), events_tx).unwrap();
        match next(&events) {
            Incoming::Closed { reason } => {
                assert!(reason.contains("closed"), "{reason}");
                assert!(
                    reason.ends_with("/usr/bin/env: node: No such file or directory"),
                    "{reason}"
                );
                assert!(reason.contains("starting"), "{reason}");
                assert!(reason.len() < 600, "long lines are cut: {reason}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn closing_the_output_reports_closed() {
        let ((client_r, client_w), (_server_r, server_w)) = pipe_pair();
        let (events_tx, events) = channel();
        let _client = Client::from_io(3, client_r, client_w, events_tx);
        drop(server_w);
        match next(&events) {
            Incoming::Closed { reason } => assert!(reason.contains("closed")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn notify_writes_a_message_without_id() {
        let ((client_r, client_w), (server_r, _server_w)) = pipe_pair();
        let (events_tx, _events) = channel();
        let client = Client::from_io(5, client_r, client_w, events_tx);
        assert!(client.notify("initialized", json!({})));
        let mut server_in = BufReader::new(server_r);
        let sent = framing::read_message(&mut server_in).unwrap().unwrap();
        assert_eq!(sent["method"], "initialized");
        assert!(sent.get("id").is_none());
    }

    #[test]
    fn spawn_of_a_missing_program_fails_with_not_found() {
        let (events_tx, _events) = channel();
        let argv = vec!["robotou-no-such-server-binary".to_string()];
        let err = Client::spawn(6, &argv, &std::env::temp_dir(), events_tx)
            .err()
            .expect("missing binary must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn empty_command_is_invalid() {
        let err = spawn_process(&[], &std::env::temp_dir()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
