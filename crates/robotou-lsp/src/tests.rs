//! Manager tests against a fake language server that runs on a thread over in-memory pipes.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::{DocSync, LocationKind, LspCall, LspCallKind, LspPos, LspRange, LspReply};
use serde_json::{json, Value};

use crate::client::{Client, ClientId, Incoming};
use crate::convert::path_to_uri;
use crate::framing::{read_message, write_message};
use crate::testpipe::pipe_pair;
use crate::{LspConfig, LspManager, ServerState, Spawner};

const TIMEOUT: Duration = Duration::from_secs(10);

/// How the fake server behaves.
#[derive(Clone, Default)]
struct FakeOpts {
    incremental: bool,
    encoding: Option<&'static str>,
    /// Wire range of the diagnostic published after every didOpen.
    diagnostic: Option<(u32, u32, u32, u32)>,
    crash_on_hover: bool,
    /// Canned results by method name.
    canned: HashMap<String, Value>,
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
fn fake_spawner(opts: FakeOpts, log: Sender<Value>, spawns: Arc<AtomicUsize>) -> Spawner {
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

fn config(rust_command: &str) -> LspConfig {
    LspConfig::from_toml(&format!("[lsp.rust]\ncommand = [\"{rust_command}\"]")).unwrap()
}

/// A temporary project with a `Cargo.toml`, so rust files get that directory as their root.
fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("robotou-lsp-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    dir
}

struct Harness {
    manager: LspManager,
    log: Receiver<Value>,
    spawns: Arc<AtomicUsize>,
}

fn harness(name: &str, opts: FakeOpts) -> (Harness, PathBuf) {
    let root = project(name);
    let (log_tx, log) = channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawner = fake_spawner(opts, log_tx, spawns.clone());
    let manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), spawner);
    (
        Harness {
            manager,
            log,
            spawns,
        },
        root,
    )
}

/// Polls until the server for rust is running. Returns the replies seen on the way.
fn wait_running(manager: &mut LspManager) -> Vec<LspReply> {
    let start = Instant::now();
    let mut all = Vec::new();
    loop {
        all.extend(manager.poll());
        if manager
            .status()
            .iter()
            .any(|status| status.state == ServerState::Running)
        {
            return all;
        }
        assert!(start.elapsed() < TIMEOUT, "server never became ready");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Polls until `done` is true for the replies collected so far.
fn collect(manager: &mut LspManager, mut done: impl FnMut(&[LspReply]) -> bool) -> Vec<LspReply> {
    let start = Instant::now();
    let mut all = Vec::new();
    loop {
        all.extend(manager.poll());
        if done(&all) {
            return all;
        }
        assert!(
            start.elapsed() < TIMEOUT,
            "timed out; replies so far: {all:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// Waits for a logged message that satisfies `pred`.
fn expect_log(log: &Receiver<Value>, pred: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        let left = TIMEOUT.saturating_sub(start.elapsed());
        let message = log
            .recv_timeout(left)
            .expect("the fake server did not receive the expected message");
        if pred(&message) {
            return message;
        }
    }
}

fn method_is(name: &'static str) -> impl Fn(&Value) -> bool {
    move |message| message.get("method").and_then(Value::as_str) == Some(name)
}

fn open(path: &Path, version: u64, text: &str) -> DocSync {
    DocSync::Open {
        path: path.to_path_buf(),
        version,
        text: text.to_string(),
        language: "rust".into(),
    }
}

fn call(path: &Path, version: u64, kind: LspCallKind) -> LspCall {
    LspCall {
        path: path.to_path_buf(),
        version,
        kind,
    }
}

fn wire_len(text: &str) -> u32 {
    text.encode_utf16().count() as u32
}

#[test]
fn lazy_start_and_document_sent_after_initialize() {
    let (mut h, root) = harness("lazy", FakeOpts::default());
    let file = root.join("src").join("main.rs");
    assert_eq!(
        h.spawns.load(Ordering::SeqCst),
        0,
        "nothing starts before a file is opened"
    );
    h.manager.sync(open(&file, 1, "fn main() {}\n"));
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);

    wait_running(&mut h.manager);
    let did_open = expect_log(&h.log, method_is("textDocument/didOpen"));
    assert_eq!(did_open["params"]["textDocument"]["text"], "fn main() {}\n");
    assert_eq!(did_open["params"]["textDocument"]["languageId"], "rust");
    assert_eq!(
        did_open["params"]["textDocument"]["uri"],
        path_to_uri(&file).unwrap()
    );

    // Another file in the same root shares the server.
    let other = root.join("src").join("lib.rs");
    h.manager.sync(open(&other, 1, ""));
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);
    assert_eq!(h.manager.status().len(), 1);
}

#[test]
fn incremental_changes_use_protocol_offsets() {
    for (encoding, start, end) in [(None, 3, 4), (Some("utf-8"), 5, 6)] {
        let opts = FakeOpts {
            incremental: true,
            encoding,
            ..FakeOpts::default()
        };
        let (mut h, root) = harness("incremental", opts);
        let file = root.join("src").join("main.rs");
        h.manager.sync(open(&file, 1, "a😀b\n"));
        wait_running(&mut h.manager);
        expect_log(&h.log, method_is("textDocument/didOpen"));

        // Replace the `b` (char 2) with `c`.
        h.manager.sync(DocSync::Change {
            path: file.clone(),
            version: 2,
            changes: vec![(
                Some(LspRange::new(LspPos::new(0, 2), LspPos::new(0, 3))),
                "c".into(),
            )],
        });
        let change = expect_log(&h.log, method_is("textDocument/didChange"));
        assert_eq!(change["params"]["textDocument"]["version"], 2);
        let edit = &change["params"]["contentChanges"][0];
        assert_eq!(edit["range"]["start"]["character"], start);
        assert_eq!(edit["range"]["end"]["character"], end);
        assert_eq!(edit["text"], "c");
    }
}

#[test]
fn full_sync_sends_the_whole_text() {
    let opts = FakeOpts {
        incremental: false,
        ..FakeOpts::default()
    };
    let (mut h, root) = harness("full", opts);
    let file = root.join("src").join("main.rs");
    h.manager.sync(open(&file, 1, "x\n"));
    wait_running(&mut h.manager);
    expect_log(&h.log, method_is("textDocument/didOpen"));
    h.manager.sync(DocSync::Change {
        path: file.clone(),
        version: 2,
        changes: vec![(
            Some(LspRange::new(LspPos::new(0, 1), LspPos::new(0, 1))),
            "yz".into(),
        )],
    });
    let change = expect_log(&h.log, method_is("textDocument/didChange"));
    assert_eq!(
        change["params"]["contentChanges"],
        json!([{"text": "xyz\n"}])
    );
}

#[test]
fn diagnostics_convert_utf16_columns_to_chars() {
    let head = "let s = \"😀\"; let bad: i32 = ";
    let text = format!("{head}\"a\";\n");
    let start = wire_len(head);
    let opts = FakeOpts {
        diagnostic: Some((0, start, 0, start + 3)),
        ..FakeOpts::default()
    };
    let (mut h, root) = harness("diagnostics", opts);
    let file = root.join("src").join("main.rs");
    h.manager.sync(open(&file, 4, &text));
    let replies = collect(&mut h.manager, |all| {
        all.iter()
            .any(|r| matches!(r, LspReply::Diagnostics { .. }))
    });
    let LspReply::Diagnostics {
        path,
        version,
        items,
    } = replies
        .iter()
        .find(|r| matches!(r, LspReply::Diagnostics { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(path, &file);
    assert_eq!(*version, Some(4));
    let diag = &items[0];
    let chars_before = head.chars().count() as u32;
    assert_eq!(diag.range.start, LspPos::new(0, chars_before));
    assert_eq!(diag.range.end, LspPos::new(0, chars_before + 3));
    assert_eq!(diag.severity, robotou_core::Severity::Error);
    assert_eq!(diag.code.as_deref(), Some("E0308"));
    assert_eq!(diag.source.as_deref(), Some("fake"));
}

#[test]
fn definition_becomes_locations_with_a_path() {
    let root = project("definition");
    let other = root.join("src").join("lib.rs");
    let opts = FakeOpts {
        canned: HashMap::from([(
            "textDocument/definition".to_string(),
            json!([{
                "uri": path_to_uri(&other).unwrap(),
                "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 7}},
            }]),
        )]),
        ..FakeOpts::default()
    };
    let (log_tx, _log) = channel();
    let spawner = fake_spawner(opts, log_tx, Arc::new(AtomicUsize::new(0)));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), spawner);
    let file = root.join("src").join("main.rs");
    manager.sync(open(&file, 1, "fn main() {}\n"));
    wait_running(&mut manager);
    manager.call(call(
        &file,
        1,
        LspCallKind::Definition {
            pos: LspPos::new(0, 3),
        },
    ));
    let replies = collect(&mut manager, |all| {
        all.iter().any(|r| matches!(r, LspReply::Locations { .. }))
    });
    let LspReply::Locations { kind, items, .. } = replies
        .iter()
        .find(|r| matches!(r, LspReply::Locations { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(*kind, LocationKind::Definition);
    assert_eq!(items[0].path, other);
    assert_eq!(items[0].range.start, LspPos::new(2, 4));
}

#[test]
fn completion_text_edits_use_char_ranges() {
    let head = "let s = \"😀\"; s.";
    let text = format!("{head}pu");
    let start = wire_len(head);
    let opts = FakeOpts {
        canned: HashMap::from([(
            "textDocument/completion".to_string(),
            json!({"isIncomplete": false, "items": [
                {
                    "label": "push",
                    "kind": 2,
                    "detail": "fn push(&mut self)",
                    "textEdit": {
                        "range": {
                            "start": {"line": 0, "character": start},
                            "end": {"line": 0, "character": start + 2},
                        },
                        "newText": "push_str",
                    },
                    "additionalTextEdits": [{
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                        "newText": "use x;\n",
                    }],
                },
                {"label": "plain"},
            ]}),
        )]),
        ..FakeOpts::default()
    };
    let (mut h, root) = harness("completion", opts);
    let file = root.join("src").join("main.rs");
    h.manager.sync(open(&file, 1, &text));
    wait_running(&mut h.manager);
    let cursor = LspPos::new(0, head.chars().count() as u32 + 2);
    h.manager.call(call(
        &file,
        1,
        LspCallKind::Completion {
            pos: cursor,
            trigger: None,
        },
    ));
    let replies = collect(&mut h.manager, |all| {
        all.iter().any(|r| matches!(r, LspReply::Completion { .. }))
    });
    let LspReply::Completion { items, .. } = replies
        .iter()
        .find(|r| matches!(r, LspReply::Completion { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    let chars = head.chars().count() as u32;
    assert_eq!(items[0].kind, "method");
    assert_eq!(items[0].detail, "fn push(&mut self)");
    assert_eq!(
        items[0].insert.range,
        LspRange::new(LspPos::new(0, chars), LspPos::new(0, chars + 2))
    );
    assert_eq!(items[0].insert.text, "push_str");
    assert_eq!(items[0].extra_edits[0].text, "use x;\n");
    // No textEdit: the word being typed is replaced.
    assert_eq!(
        items[1].insert.range,
        LspRange::new(LspPos::new(0, chars), LspPos::new(0, chars + 2))
    );
    assert_eq!(items[1].insert.text, "plain");
}

#[test]
fn stale_completion_is_dropped_but_fresh_ones_arrive() {
    let head = "let s = 1; s.";
    let opts = FakeOpts {
        canned: HashMap::from([(
            "textDocument/completion".to_string(),
            json!({"isIncomplete": false, "items": [{"label": "abs"}]}),
        )]),
        ..FakeOpts::default()
    };
    let (mut h, root) = harness("stale", opts);
    let file = root.join("src").join("main.rs");
    h.manager.sync(open(&file, 1, head));
    wait_running(&mut h.manager);
    let pos = LspPos::new(0, head.chars().count() as u32);
    h.manager.call(call(
        &file,
        1,
        LspCallKind::Completion {
            pos,
            trigger: Some('.'),
        },
    ));
    // The buffer changes before the answer is read.
    h.manager.sync(DocSync::Change {
        path: file.clone(),
        version: 2,
        changes: vec![(Some(LspRange::new(pos, pos)), "x".into())],
    });
    h.manager.call(call(
        &file,
        2,
        LspCallKind::Completion {
            pos: LspPos::new(0, pos.col + 1),
            trigger: None,
        },
    ));
    let replies = collect(&mut h.manager, |all| {
        all.iter().any(|r| matches!(r, LspReply::Completion { .. }))
    });
    let completions: Vec<&LspReply> = replies
        .iter()
        .filter(|r| matches!(r, LspReply::Completion { .. }))
        .collect();
    assert_eq!(completions.len(), 1, "only the fresh answer is shown");
    assert!(matches!(
        completions[0],
        LspReply::Completion { version: 2, .. }
    ));
}

#[test]
fn calls_before_initialize_are_answered_later() {
    let opts = FakeOpts {
        canned: HashMap::from([(
            "textDocument/hover".to_string(),
            json!({"contents": {"kind": "markdown", "value": "```rust\nfn f()\n```\n\nDocs for **f**"}}),
        )]),
        ..FakeOpts::default()
    };
    let (mut h, root) = harness("queued", opts);
    let file = root.join("src").join("main.rs");
    h.manager.sync(open(&file, 1, "fn f() {}\n"));
    // Still starting: the call waits in the queue.
    h.manager.call(call(
        &file,
        1,
        LspCallKind::Hover {
            pos: LspPos::new(0, 3),
        },
    ));
    let replies = collect(&mut h.manager, |all| {
        all.iter().any(|r| matches!(r, LspReply::Hover { .. }))
    });
    let LspReply::Hover { text, .. } = replies
        .iter()
        .find(|r| matches!(r, LspReply::Hover { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(text, "    fn f()\n\nDocs for f");
    expect_log(&h.log, method_is("textDocument/hover"));
}

#[test]
fn server_configuration_request_is_answered_with_nulls() {
    let (mut h, root) = harness("config", FakeOpts::default());
    h.manager
        .sync(open(&root.join("src").join("main.rs"), 1, ""));
    // The configuration request comes after `initialized`, which is sent once the initialize
    // answer is read in poll.
    wait_running(&mut h.manager);
    let reply = expect_log(&h.log, |message| {
        message.get("id") == Some(&json!("cfg")) && message.get("result").is_some()
    });
    assert_eq!(reply["result"], json!([null]));
}

#[test]
fn workspace_edits_from_apply_edit_and_rename() {
    let root = project("edits");
    let file = root.join("src").join("main.rs");
    let text = "let old = 1;\nlet é = old;\n";
    let uri = path_to_uri(&file).unwrap();
    let edits = json!([{"range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 5}}, "newText": "new"}]);
    let opts = FakeOpts {
        canned: HashMap::from([
            (
                "applyEdit".to_string(),
                json!({"label": "fix", "edit": {"changes": {uri.clone(): edits}}}),
            ),
            (
                "textDocument/rename".to_string(),
                json!({"changes": {uri.clone(): [{"range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 7}}, "newText": "fresh"}]}}),
            ),
        ]),
        ..FakeOpts::default()
    };
    let (log_tx, _log) = channel();
    let spawner = fake_spawner(opts.clone(), log_tx, Arc::new(AtomicUsize::new(0)));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), spawner);
    manager.sync(open(&file, 1, text));
    wait_running(&mut manager);

    manager.call(call(
        &file,
        1,
        LspCallKind::ExecuteCommand {
            command: "fix".into(),
            arguments: vec![],
        },
    ));
    let replies = collect(&mut manager, |all| {
        all.iter()
            .any(|r| matches!(r, LspReply::WorkspaceEdit { .. }))
    });
    let LspReply::WorkspaceEdit { edits } = replies
        .iter()
        .find(|r| matches!(r, LspReply::WorkspaceEdit { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(edits[0].0, file);
    assert_eq!(
        edits[0].1[0].range,
        LspRange::new(LspPos::new(1, 4), LspPos::new(1, 5))
    );
    assert_eq!(edits[0].1[0].text, "new");

    // Rename: the line has a two-byte char before the edit, but this edit is on line 0.
    manager.call(call(
        &file,
        1,
        LspCallKind::Rename {
            pos: LspPos::new(0, 4),
            new_name: "fresh".into(),
        },
    ));
    let replies = collect(&mut manager, |all| {
        all.iter()
            .filter(|r| matches!(r, LspReply::WorkspaceEdit { .. }))
            .count()
            >= 1
    });
    let LspReply::WorkspaceEdit { edits } = replies
        .iter()
        .find(|r| matches!(r, LspReply::WorkspaceEdit { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(edits[0].1[0].text, "fresh");
    assert_eq!(
        edits[0].1[0].range,
        LspRange::new(LspPos::new(0, 4), LspPos::new(0, 7))
    );
}

#[test]
fn missing_server_reports_once_per_language() {
    let root = project("missing");
    let (log_tx, _log) = channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawner = fake_spawner(FakeOpts::default(), log_tx, spawns.clone());
    let mut manager = LspManager::with_spawner(config("missing-server"), root.clone(), spawner);
    let first = root.join("src").join("main.rs");
    let second = root.join("src").join("lib.rs");
    manager.sync(open(&first, 1, ""));
    manager.sync(open(&second, 1, ""));
    let replies = manager.poll();
    let statuses: Vec<&LspReply> = replies
        .iter()
        .filter(|r| matches!(r, LspReply::Status { .. }))
        .collect();
    assert_eq!(statuses.len(), 1);
    assert_eq!(
        statuses[0],
        &LspReply::Status {
            message: "missing-server not found".into()
        }
    );
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    assert!(manager.status().is_empty());
    // Calls are quietly ignored.
    manager.call(call(
        &first,
        1,
        LspCallKind::Hover {
            pos: LspPos::new(0, 0),
        },
    ));
    assert!(manager.poll().is_empty());
}

#[test]
fn unknown_languages_are_ignored() {
    let (mut h, root) = harness("unknown", FakeOpts::default());
    h.manager.sync(open(&root.join("README.md"), 1, "# hi"));
    assert_eq!(h.spawns.load(Ordering::SeqCst), 0);
    assert!(h.manager.poll().is_empty());
    assert!(h.manager.status().is_empty());
}

#[test]
fn closed_documents_get_no_answers() {
    let opts = FakeOpts {
        canned: HashMap::from([("textDocument/definition".to_string(), json!([]))]),
        ..FakeOpts::default()
    };
    let (mut h, root) = harness("close", opts);
    let file = root.join("src").join("main.rs");
    h.manager.sync(open(&file, 1, "fn f() {}\n"));
    wait_running(&mut h.manager);
    h.manager.sync(DocSync::Close { path: file.clone() });
    // The hover is for a closed document and must be ignored. The definition after it is for an
    // open one; its answer proves the manager processed the hover call too.
    h.manager.call(call(
        &file,
        1,
        LspCallKind::Hover {
            pos: LspPos::new(0, 0),
        },
    ));
    h.manager.sync(open(&file, 2, "fn f() {}\n"));
    h.manager.call(call(
        &file,
        2,
        LspCallKind::Definition {
            pos: LspPos::new(0, 0),
        },
    ));
    let replies = collect(&mut h.manager, |all| {
        all.iter().any(|r| matches!(r, LspReply::Locations { .. }))
    });
    assert!(replies.iter().all(|r| !matches!(r, LspReply::Hover { .. })));
}

#[test]
fn crash_sets_failed_state_and_restart_recovers() {
    let opts = FakeOpts {
        crash_on_hover: true,
        ..FakeOpts::default()
    };
    let (mut h, root) = harness("crash", opts);
    let file = root.join("src").join("main.rs");
    h.manager.sync(open(&file, 1, "fn f() {}\n"));
    wait_running(&mut h.manager);
    h.manager.call(call(
        &file,
        1,
        LspCallKind::Hover {
            pos: LspPos::new(0, 0),
        },
    ));
    let replies = collect(&mut h.manager, |all| {
        all.iter().any(|r| matches!(r, LspReply::Status { .. }))
    });
    assert!(replies
        .iter()
        .any(|r| matches!(r, LspReply::Status { message } if message.contains("stopped"))));
    let status = h.manager.status();
    assert_eq!(status.len(), 1);
    assert!(matches!(status[0].state, ServerState::Failed(_)));
    assert!(status[0].last_error.is_some());

    h.manager.restart("rust", &root);
    wait_running(&mut h.manager);
    expect_log(&h.log, method_is("textDocument/didOpen"));
}

#[test]
fn shutdown_stops_everything() {
    let (mut h, root) = harness("shutdown", FakeOpts::default());
    h.manager
        .sync(open(&root.join("src").join("main.rs"), 1, ""));
    wait_running(&mut h.manager);
    h.manager.shutdown_all();
    assert!(h.manager.status().is_empty());
}

/// The language-server test against pyright. Needs `pyright-langserver` on PATH and takes a few
/// seconds. Run with `cargo test -p robotou-lsp -- --ignored`.
#[test]
#[ignore = "needs pyright-langserver on PATH"]
fn pyright_reports_a_type_error() {
    let dir = std::env::temp_dir().join(format!("robotou-lsp-pyright-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("x.py");
    fs::write(&file, "x: int = \"a\"\n").unwrap();
    let mut manager = LspManager::new(LspConfig::defaults(), dir.clone());
    manager.sync(DocSync::Open {
        path: file.clone(),
        version: 1,
        text: "x: int = \"a\"\n".into(),
        language: "python".into(),
    });
    let start = Instant::now();
    let mut seen = Vec::new();
    let mut found = false;
    while start.elapsed() < Duration::from_secs(20) {
        seen.extend(manager.poll());
        found = seen.iter().any(|reply| matches!(
            reply,
            LspReply::Diagnostics { items, .. } if items.iter().any(|d| d.severity == robotou_core::Severity::Error)
        ));
        if found {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    eprintln!("pyright replies: {seen:?}");
    manager.shutdown_all();
    assert!(found, "no error diagnostic within 20 s; replies: {seen:?}");
}
