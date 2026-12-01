//! A fake debug adapter for tests, over in-memory pipes.
//!
//! Its "program" is the source file named by the launch argument `source`, `lines` lines long,
//! run one line at a time: it stops at breakpoints set in that file, `next` and `stepOut` go one
//! line on, `continue` runs to the next breakpoint, and running past the last line exits with
//! code 0. `stepIn` always fails, for tests of a failed command. Every request it gets is kept,
//! in order, for the test to look at.

use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use robotou_lsp::framing::{read_message, write_message};
use robotou_lsp::UriMap;
use serde_json::{json, Value};

use crate::client::DapClient;

/// The requests a fake adapter received.
pub type Received = Arc<Mutex<Vec<Value>>>;

/// A client talking to a new fake adapter, and the requests it gets.
pub fn fake_adapter() -> (DapClient, Received) {
    fake_adapter_mapped(None)
}

/// [`fake_adapter`] with paths mapped by `map` (the fake plays a host-side adapter).
pub fn fake_adapter_mapped(map: Option<Arc<UriMap>>) -> (DapClient, Received) {
    let (to_adapter_w, to_adapter_r) = pipe();
    let (to_client_w, to_client_r) = pipe();
    let received: Received = Arc::default();
    let log = Arc::clone(&received);
    thread::spawn(move || Fake::default().run(BufReader::new(to_adapter_r), to_client_w, &log));
    let client = DapClient::from_io(BufReader::new(to_client_r), to_adapter_w, map);
    (client, received)
}

/// The commands of the requests in `received`, in order.
pub fn commands(received: &Received) -> Vec<String> {
    received
        .lock()
        .unwrap()
        .iter()
        .map(|m| m["command"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[derive(Default)]
struct Fake {
    seq: i64,
    source: String,
    lines: u32,
    line: u32,
    breakpoints: BTreeSet<u32>,
    launch_seq: Option<i64>,
}

impl Fake {
    fn run(mut self, mut input: impl BufRead, mut out: impl Write, log: &Received) {
        while let Ok(Some(request)) = read_message(&mut input) {
            log.lock().unwrap().push(request.clone());
            let command = request["command"].as_str().unwrap_or_default().to_string();
            let args = request["arguments"].clone();
            let seq = request["seq"].as_i64().unwrap_or(0);
            let mut send = |fake: &mut Fake, message: Value| {
                fake.seq += 1;
                let mut message = message;
                message["seq"] = json!(fake.seq);
                write_message(&mut out, &message).is_ok()
            };
            let ok = |body: Value| {
                json!({"type": "response", "request_seq": seq, "command": command,
                       "success": true, "body": body})
            };
            match command.as_str() {
                "initialize" => {
                    send(
                        &mut self,
                        ok(json!({"supportsConfigurationDoneRequest": true})),
                    );
                }
                "launch" => {
                    // The program is its own source when no `source` is given.
                    self.source = args["source"]
                        .as_str()
                        .or(args["program"].as_str())
                        .unwrap_or_default()
                        .to_string();
                    self.lines = args["lines"].as_u64().unwrap_or(10) as u32;
                    self.launch_seq = Some(seq);
                    send(&mut self, json!({"type": "event", "event": "initialized"}));
                }
                "setBreakpoints" => {
                    let path = args["source"]["path"].as_str().unwrap_or_default();
                    let lines: Vec<u32> = args["breakpoints"]
                        .as_array()
                        .map(|list| {
                            list.iter()
                                .filter_map(|b| b["line"].as_u64())
                                .map(|l| l as u32)
                                .collect()
                        })
                        .unwrap_or_default();
                    let ours = path == self.source;
                    if ours {
                        self.breakpoints = lines.iter().copied().collect();
                    }
                    let list: Vec<Value> = lines
                        .iter()
                        .enumerate()
                        .map(|(i, l)| {
                            json!({"id": i + 1, "verified": ours && *l <= self.lines,
                                   "line": l, "source": {"path": path}})
                        })
                        .collect();
                    send(&mut self, ok(json!({"breakpoints": list})));
                }
                "configurationDone" => {
                    send(&mut self, ok(Value::Null));
                    if let Some(launch) = self.launch_seq.take() {
                        send(
                            &mut self,
                            json!({"type": "response", "request_seq": launch,
                                   "command": "launch", "success": true}),
                        );
                    }
                    self.line = 0;
                    self.run_to_breakpoint(&mut send);
                }
                "stackTrace" => {
                    let frames = json!([
                        {"id": 0, "name": "inner", "line": self.line, "column": 1,
                         "source": {"name": "main", "path": self.source}},
                        {"id": 1, "name": "main", "line": 1, "column": 1,
                         "source": {"name": "main", "path": self.source}}
                    ]);
                    send(
                        &mut self,
                        ok(json!({"stackFrames": frames, "totalFrames": 2})),
                    );
                }
                "scopes" => {
                    let scopes = json!([
                        {"name": "Locals", "variablesReference": 1, "expensive": false},
                        {"name": "Registers", "variablesReference": 2, "expensive": false,
                         "presentationHint": "registers"}
                    ]);
                    send(&mut self, ok(json!({"scopes": scopes})));
                }
                "variables" => {
                    let vars = match args["variablesReference"].as_i64() {
                        Some(1) => json!([
                            {"name": "line", "value": self.line.to_string(), "type": "u32",
                             "variablesReference": 0},
                            {"name": "point", "value": "Point", "variablesReference": 10}
                        ]),
                        Some(10) => json!([
                            {"name": "x", "value": "1", "variablesReference": 0},
                            {"name": "y", "value": "2", "variablesReference": 0}
                        ]),
                        Some(2) => {
                            json!([{"name": "rip", "value": "0x1", "variablesReference": 0}])
                        }
                        _ => json!([]),
                    };
                    send(&mut self, ok(json!({"variables": vars})));
                }
                "next" | "stepOut" => {
                    send(&mut self, ok(Value::Null));
                    self.line += 1;
                    if self.line > self.lines {
                        self.exit(&mut send);
                    } else {
                        send(
                            &mut self,
                            json!({"type": "event", "event": "stopped",
                                   "body": {"threadId": 1, "reason": "step"}}),
                        );
                    }
                }
                "stepIn" => {
                    send(
                        &mut self,
                        json!({"type": "response", "request_seq": seq, "command": command,
                               "success": false, "message": "cannot step in here"}),
                    );
                }
                "continue" => {
                    send(&mut self, ok(json!({"allThreadsContinued": true})));
                    self.run_to_breakpoint(&mut send);
                }
                "pause" => {
                    send(&mut self, ok(Value::Null));
                    send(
                        &mut self,
                        json!({"type": "event", "event": "stopped",
                               "body": {"threadId": 1, "reason": "pause"}}),
                    );
                }
                "disconnect" => {
                    send(&mut self, ok(Value::Null));
                    send(&mut self, json!({"type": "event", "event": "terminated"}));
                    return;
                }
                _ => {
                    send(&mut self, ok(Value::Null));
                }
            }
        }
    }

    fn run_to_breakpoint(&mut self, send: &mut impl FnMut(&mut Fake, Value) -> bool) {
        let next = self
            .breakpoints
            .iter()
            .copied()
            .find(|&l| l > self.line && l <= self.lines);
        send(
            self,
            json!({"type": "event", "event": "output",
                   "body": {"category": "stdout", "output": format!("ran from {}\n", self.line)}}),
        );
        match next {
            Some(line) => {
                self.line = line;
                send(
                    self,
                    json!({"type": "event", "event": "stopped",
                           "body": {"threadId": 1, "reason": "breakpoint"}}),
                );
            }
            None => self.exit(send),
        }
    }

    fn exit(&mut self, send: &mut impl FnMut(&mut Fake, Value) -> bool) {
        send(
            self,
            json!({"type": "event", "event": "exited", "body": {"exitCode": 0}}),
        );
        send(self, json!({"type": "event", "event": "terminated"}));
    }
}

/// A one-way in-memory byte pipe: what the writer writes, the reader reads; the reader sees
/// the end once the writer is dropped.
fn pipe() -> (PipeWriter, PipeReader) {
    let (tx, rx) = channel();
    (
        PipeWriter(tx),
        PipeReader {
            rx,
            buf: Vec::new(),
            pos: 0,
        },
    )
}

struct PipeWriter(Sender<Vec<u8>>);

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .send(data.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct PipeReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}
