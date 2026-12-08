//! One debug adapter process and the messages to and from it.
//!
//! The adapter's stdout is read on a thread and its stdin written on another, so the app never
//! blocks; what arrives is queued for [`DapClient::try_recv`]. Requests the adapter sends back
//! (such as `runInTerminal`) are answered as not supported. When a [`UriMap`] is given, every
//! message going out has cache paths replaced by host paths, and every message coming in the
//! reverse.

use std::io::{self, BufReader, Read, Write};
#[cfg(any(test, feature = "testing"))]
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use robotou_lsp::framing::{read_message, write_message};
#[cfg(any(test, feature = "testing"))]
use robotou_lsp::process::start_local;
use robotou_lsp::process::{Process, Started};
use robotou_lsp::UriMap;
use serde_json::{json, Value};

/// How much of the adapter's stderr is kept, for saying why it ended.
const STDERR_KEEP: usize = 4096;

/// A message from the adapter, or the end of the conversation.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// The answer to the request numbered `request_seq`.
    Response {
        request_seq: i64,
        command: String,
        success: bool,
        message: Option<String>,
        body: Value,
    },
    /// Something happened: `stopped`, `output`, `exited`, …
    Event { event: String, body: Value },
    /// The adapter's output ended (it exited or the connection to it was lost), with what it
    /// last wrote to stderr when anything.
    Closed(String),
}

/// A running debug adapter.
pub struct DapClient {
    outgoing: Option<Sender<Value>>,
    /// Requests not handed to the writer yet, in order: they wait for a lost connection.
    deferred: Vec<Value>,
    incoming: Receiver<Incoming>,
    seq: Arc<AtomicI64>,
    child: Option<Box<dyn Process>>,
    stderr: Arc<Mutex<String>>,
    transport: Arc<Mutex<Option<TransportStatus>>>,
}

#[derive(Clone)]
struct TransportStatus {
    waiting: Arc<dyn Fn() -> bool + Send + Sync>,
    failure: Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

impl DapClient {
    /// Starts `argv` as a child in `cwd`, for tests, and talks to it over its stdio.
    #[cfg(any(test, feature = "testing"))]
    pub fn spawn(argv: &[String], cwd: &Path, map: Option<Arc<UriMap>>) -> io::Result<DapClient> {
        Ok(DapClient::over(start_local(argv, cwd)?, map))
    }

    /// Talks to the adapter `started` (here or on a host) over its stdio.
    pub fn over(started: Started, map: Option<Arc<UriMap>>) -> DapClient {
        let Started {
            stdout,
            stdin,
            stderr,
            process,
        } = started;
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = stderr {
            let tail = Arc::clone(&stderr_tail);
            thread::spawn(move || keep_tail(stderr, &tail));
        }
        let mut client = DapClient::connect(BufReader::new(stdout), stdin, map, stderr_tail);
        client.child = Some(process);
        client
    }

    /// Talks to an adapter over `reader` and `writer` (tests use in-memory pipes).
    pub fn from_io(
        reader: impl io::BufRead + Send + 'static,
        writer: impl Write + Send + 'static,
        map: Option<Arc<UriMap>>,
    ) -> DapClient {
        DapClient::connect(reader, writer, map, Arc::default())
    }

    /// The threads for `reader` and `writer`; `stderr` is where the adapter's stderr is kept.
    fn connect(
        reader: impl io::BufRead + Send + 'static,
        writer: impl Write + Send + 'static,
        map: Option<Arc<UriMap>>,
        stderr: Arc<Mutex<String>>,
    ) -> DapClient {
        let (out_tx, out_rx) = channel::<Value>();
        let (in_tx, in_rx) = channel::<Incoming>();
        let seq = Arc::new(AtomicI64::new(1));
        let transport: Arc<Mutex<Option<TransportStatus>>> = Arc::default();
        let out_map = map.clone();
        thread::spawn(move || write_loop(out_rx, writer, out_map));
        let replies = out_tx.clone();
        let reader_seq = Arc::clone(&seq);
        let reader_stderr = Arc::clone(&stderr);
        let reader_transport = Arc::clone(&transport);
        thread::spawn(move || {
            read_loop(reader, &in_tx, &replies, &reader_seq, map);
            // Give the stderr reader a moment to take the last words.
            thread::sleep(Duration::from_millis(50));
            let transport_why = reader_transport
                .lock()
                .ok()
                .and_then(|status| status.as_ref().and_then(|status| (status.failure)()));
            let why = transport_why.unwrap_or_else(|| {
                reader_stderr
                    .lock()
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            });
            let _ = in_tx.send(Incoming::Closed(why));
        });
        DapClient {
            outgoing: Some(out_tx),
            deferred: Vec::new(),
            incoming: in_rx,
            seq,
            child: None,
            stderr,
            transport,
        }
    }

    /// Adds the state of a stream that waits and reconnects below DAP.
    pub fn with_connection_status(
        self,
        waiting: Arc<dyn Fn() -> bool + Send + Sync>,
        failure: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> DapClient {
        *self.transport.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(TransportStatus { waiting, failure });
        self
    }

    /// The adapter still runs, but its stream is waiting for the host connection.
    pub fn connection_lost(&self) -> bool {
        self.transport
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|status| (status.waiting)())
    }

    /// Sends the request `command` with `arguments`; returns its sequence number, which the
    /// response's `request_seq` names. Protocol work made during an outage waits in order until
    /// the stream is back. `None` when the adapter is gone.
    pub fn request(&mut self, command: &str, arguments: Value) -> Option<i64> {
        let at = self.deferred.len();
        self.request_at(at, command, arguments)
    }

    /// [`DapClient::request`] for `setBreakpoints`: takes the place of one for the same file that
    /// still waits, and goes before a waiting `configurationDone`, which lets the program run.
    pub(crate) fn set_breakpoints(&mut self, arguments: Value) -> Option<i64> {
        let same = |m: &Value| {
            m["command"] == "setBreakpoints" && m["arguments"]["source"] == arguments["source"]
        };
        if let Some(at) = self.deferred.iter().position(same) {
            let seq = self.deferred[at]["seq"].as_i64();
            self.deferred[at]["arguments"] = arguments;
            return seq.filter(|_| self.flush_deferred());
        }
        let done = |m: &Value| m["command"] == "configurationDone";
        let at = self.deferred.iter().position(done);
        let at = at.unwrap_or(self.deferred.len());
        self.request_at(at, "setBreakpoints", arguments)
    }

    fn request_at(&mut self, at: usize, command: &str, arguments: Value) -> Option<i64> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let message = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        });
        // Kept first, then sent: the connection may go at any moment in between.
        self.deferred.insert(at, message);
        self.flush_deferred().then_some(seq)
    }

    /// Sends the requests that wait, unless the connection is still lost. False when the adapter
    /// is gone.
    pub(crate) fn flush_deferred(&mut self) -> bool {
        let lost = self.connection_lost();
        let Some(outgoing) = &self.outgoing else {
            return false;
        };
        if lost {
            return true;
        }
        for message in self.deferred.drain(..) {
            if outgoing.send(message).is_err() {
                return false;
            }
        }
        true
    }

    /// The next message, if one has arrived.
    pub fn try_recv(&self) -> Option<Incoming> {
        self.incoming.try_recv().ok()
    }

    /// What the adapter last wrote to stderr.
    pub fn stderr_tail(&self) -> String {
        self.stderr.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Ends the session: asks the adapter to stop the program and leave, then kills it if it is
    /// still there after `grace`.
    pub fn stop(mut self, grace: Duration) {
        let waiting = self.connection_lost();
        if !waiting {
            self.request("disconnect", json!({"terminateDebuggee": true}));
        }
        // Dropping the sender lets the writer finish what is queued, then close stdin.
        self.outgoing = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        if waiting {
            child.kill();
            return;
        }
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
}

impl Drop for DapClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill();
        }
    }
}

fn write_loop(outgoing: Receiver<Value>, mut writer: impl Write, map: Option<Arc<UriMap>>) {
    for message in outgoing {
        let message = match &map {
            Some(map) => map.to_remote(message),
            None => message,
        };
        if let Err(err) = write_message(&mut writer, &message) {
            tracing::debug!("debug adapter write failed: {err}");
            return;
        }
    }
}

fn read_loop(
    mut reader: impl io::BufRead,
    incoming: &Sender<Incoming>,
    replies: &Sender<Value>,
    seq: &AtomicI64,
    map: Option<Arc<UriMap>>,
) {
    loop {
        let message = match read_message(&mut reader) {
            Ok(Some(message)) => message,
            Ok(None) => return,
            Err(err) => {
                tracing::debug!("debug adapter read failed: {err}");
                return;
            }
        };
        let message = match &map {
            Some(map) => map.to_local(message),
            None => message,
        };
        let kind = message["type"].as_str().unwrap_or_default();
        let item = match kind {
            "response" => Incoming::Response {
                request_seq: message["request_seq"].as_i64().unwrap_or(-1),
                command: message["command"].as_str().unwrap_or_default().to_string(),
                success: message["success"].as_bool().unwrap_or(false),
                message: message["message"].as_str().map(str::to_string),
                body: message["body"].clone(),
            },
            "event" => Incoming::Event {
                event: message["event"].as_str().unwrap_or_default().to_string(),
                body: message["body"].clone(),
            },
            "request" => {
                // Reverse requests (runInTerminal, startDebugging) are not supported.
                let _ = replies.send(json!({
                    "seq": seq.fetch_add(1, Ordering::SeqCst),
                    "type": "response",
                    "request_seq": message["seq"],
                    "command": message["command"],
                    "success": false,
                    "message": "not supported by robotou",
                }));
                continue;
            }
            _ => continue,
        };
        if incoming.send(item).is_err() {
            return;
        }
    }
}

/// Keeps the last [`STDERR_KEEP`] bytes of `stream` in `tail`.
fn keep_tail(mut stream: impl Read, tail: &Mutex<String>) {
    let mut chunk = [0u8; 1024];
    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        let mut text = tail.lock().unwrap_or_else(|e| e.into_inner());
        text.push_str(&String::from_utf8_lossy(&chunk[..n]));
        let cut = text.len().saturating_sub(STDERR_KEEP);
        let cut = (cut..text.len())
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(text.len());
        text.drain(..cut);
    }
}
