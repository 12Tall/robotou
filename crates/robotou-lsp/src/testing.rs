//! A fake language server that runs on a thread over in-memory pipes, for tests of this crate and
//! of the app. Enabled by the `testing` feature; the app's tests build an [`LspManager`] with
//! [`fake_manager`].

use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use serde_json::{json, Value};

use crate::client::{Client, ClientId, Incoming};
use crate::framing::{read_message, write_message};
use crate::testpipe::pipe_pair;
use crate::{LspConfig, LspManager, Spawner};

/// How the fake server behaves.
#[derive(Clone, Default)]
pub struct FakeOpts {
    pub incremental: bool,
    pub encoding: Option<&'static str>,
    /// Wire range of the diagnostic published after every didOpen.
    pub diagnostic: Option<(u32, u32, u32, u32)>,
    pub crash_on_hover: bool,
    /// Canned results by method name.
    pub canned: HashMap<String, Value>,
}

fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// Serves initialize, the notifications and the canned methods. Everything it receives is sent
/// to `log`, including the client's own responses.
fn fake_server(
    opts: FakeOpts,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    log: Sender<Value>,
) {
    let mut reader = BufReader::new(reader);
    let mut writer = writer;
    let mut answer = move |message: Value| {
        let _ = write_message(&mut writer, &message);
    };
    while let Ok(Some(message)) = read_message(&mut reader) {
        let _ = log.send(message.clone());
        let Some(method) = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match method.as_str() {
            "exit" => return,
            "initialized" => answer(json!({
                "jsonrpc": "2.0",
                "id": "cfg",
                "method": "workspace/configuration",
                "params": {"items": [{"section": "rust-analyzer"}]},
            })),
            "textDocument/didOpen" => {
                if let Some((sl, sc, el, ec)) = opts.diagnostic {
                    answer(json!({
                        "jsonrpc": "2.0",
                        "method": "textDocument/publishDiagnostics",
                        "params": {
                            "uri": params["textDocument"]["uri"],
                            "version": params["textDocument"]["version"],
                            "diagnostics": [{
                                "range": {
                                    "start": {"line": sl, "character": sc},
                                    "end": {"line": el, "character": ec},
                                },
                                "severity": 1,
                                "message": "mismatched types",
                                "source": "fake",
                                "code": "E0308",
                            }],
                        },
                    }));
                }
            }
            "textDocument/hover" if opts.crash_on_hover => return,
            "initialize" => {
                let sync = if opts.incremental { 2 } else { 1 };
                answer(response(
                    id.unwrap_or(Value::Null),
                    json!({"capabilities": {
                        "textDocumentSync": {"openClose": true, "change": sync},
                        "positionEncoding": opts.encoding,
                        "completionProvider": {"triggerCharacters": [".", "::", "$"]},
                        "signatureHelpProvider": {
                            "triggerCharacters": ["(", "<"],
                            "retriggerCharacters": [","]
                        },
                    }}),
                ));
            }
            "shutdown" => answer(response(id.unwrap_or(Value::Null), Value::Null)),
            "workspace/executeCommand" => {
                answer(json!({
                    "jsonrpc": "2.0",
                    "id": "apply1",
                    "method": "workspace/applyEdit",
                    "params": opts.canned.get("applyEdit").cloned().unwrap_or(Value::Null),
                }));
                answer(response(id.unwrap_or(Value::Null), Value::Null));
            }
            _ => {
                let Some(id) = id else { continue };
                match opts.canned.get(&method) {
                    Some(result) => answer(response(id, result.clone())),
                    None => answer(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": "no such method"},
                    })),
                }
            }
        }
    }
}

/// A spawner that starts `fake_server` for every command except `rust-analyzer` when `missing`.
pub fn fake_spawner(opts: FakeOpts, log: Sender<Value>, spawns: Arc<AtomicUsize>) -> Spawner {
    Box::new(
        move |id: ClientId, argv: &[String], _cwd: &Path, events: Sender<(ClientId, Incoming)>| {
            if argv[0] == "missing-server" {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such file"));
            }
            spawns.fetch_add(1, Ordering::SeqCst);
            let ((client_r, client_w), (server_r, server_w)) = pipe_pair();
            let opts = opts.clone();
            let log = log.clone();
            thread::spawn(move || fake_server(opts, server_r, server_w, log));
            Ok(Client::from_io(id, client_r, client_w, events))
        },
    )
}

/// [`fake_spawner`] for a server that sees the project under other paths: its messages go
/// through `map`, as a server on a remote host's do.
pub fn fake_spawner_mapped(
    opts: FakeOpts,
    log: Sender<Value>,
    spawns: Arc<AtomicUsize>,
    map: Arc<crate::remote::UriMap>,
) -> Spawner {
    Box::new(
        move |id: ClientId, _argv: &[String], _cwd: &Path, events: Sender<(ClientId, Incoming)>| {
            spawns.fetch_add(1, Ordering::SeqCst);
            let ((client_r, client_w), (server_r, server_w)) = pipe_pair();
            let opts = opts.clone();
            let log = log.clone();
            thread::spawn(move || fake_server(opts, server_r, server_w, log));
            Ok(Client::from_io_mapped(
                id,
                client_r,
                client_w,
                events,
                Some(map.clone()),
            ))
        },
    )
}

/// A manager over the fake server, with the messages the server receives and the number of
/// servers started.
pub struct Fake {
    /// The manager under test.
    pub manager: LspManager,
    /// Every message the fake server received, client messages included.
    pub log: Receiver<Value>,
    /// How many fake servers were started.
    pub spawns: Arc<AtomicUsize>,
}

/// A manager that starts fake servers for every configured language.
pub fn fake_manager(config: LspConfig, workspace: PathBuf, opts: FakeOpts) -> Fake {
    let (log_tx, log) = channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawner = fake_spawner(opts, log_tx, spawns.clone());
    Fake {
        manager: LspManager::with_spawner(config, workspace, spawner),
        log,
        spawns,
    }
}
