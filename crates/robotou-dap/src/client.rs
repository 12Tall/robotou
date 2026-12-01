//! One debug adapter process and the messages to and from it.
//!
//! The adapter's stdout is read on a thread and its stdin written on another, so the app never
//! blocks; what arrives is queued for [`DapClient::try_recv`]. Requests the adapter sends back
//! (such as `runInTerminal`) are answered as not supported. When a [`UriMap`] is given, every
//! message going out has cache paths replaced by host paths, and every message coming in the
//! reverse.

use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use robotou_lsp::framing::{read_message, write_message};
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
    incoming: Receiver<Incoming>,
    seq: Arc<AtomicI64>,
    child: Option<Child>,
    stderr: Arc<Mutex<String>>,
}

impl DapClient {
    /// Starts `argv` in `cwd` and talks to it over its stdio.
    pub fn spawn(argv: &[String], cwd: &Path, map: Option<Arc<UriMap>>) -> io::Result<DapClient> {
        let mut child = robotou_lsp::client::spawn_process(argv, cwd)?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            thread::spawn(move || keep_tail(stderr, &tail));
        }
        let mut client =
            DapClient::connect(BufReader::new(stdout), StdinWriter(stdin), map, stderr_tail);
        client.child = Some(child);
        Ok(client)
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
        let out_map = map.clone();
        thread::spawn(move || write_loop(out_rx, writer, out_map));
        let replies = out_tx.clone();
        let reader_seq = Arc::clone(&seq);
        let reader_stderr = Arc::clone(&stderr);
        thread::spawn(move || {
            read_loop(reader, &in_tx, &replies, &reader_seq, map);
            // Give the stderr reader a moment to take the last words.
            thread::sleep(Duration::from_millis(50));
            let why = reader_stderr
                .lock()
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let _ = in_tx.send(Incoming::Closed(why));
        });
        DapClient {
            outgoing: Some(out_tx),
            incoming: in_rx,
            seq,
            child: None,
            stderr,
        }
    }

    /// Sends the request `command` with `arguments`; returns its sequence number, which the
    /// response's `request_seq` names. `None` when the adapter is gone.
    pub fn request(&mut self, command: &str, arguments: Value) -> Option<i64> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let message = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        });
        let sent = self
            .outgoing
            .as_ref()
            .is_some_and(|tx| tx.send(message).is_ok());
        sent.then_some(seq)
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
        self.request("disconnect", json!({"terminateDebuggee": true}));
        // Dropping the sender lets the writer finish what is queued, then close stdin.
        self.outgoing = None;
        let Some(mut child) = self.child.take() else {
            return;
        };
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if started.elapsed() < grace => thread::sleep(Duration::from_millis(20)),
                _ => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for DapClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Owns the child's stdin so that dropping the writer closes the pipe.
struct StdinWriter(ChildStdin);

impl Write for StdinWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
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
