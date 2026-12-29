//! Manager tests against a fake language server that runs on a thread over in-memory pipes.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::{DocSync, LocationKind, LspCall, LspCallKind, LspPos, LspRange, LspReply};
use serde_json::{json, Value};

use crate::client::{Client, ClientId, Incoming};
use crate::convert::path_to_uri;
use crate::process::{Process, Started};
use crate::testing::{fake_spawner, FakeOpts};
use crate::{LspConfig, LspManager, ServerState};

const TIMEOUT: Duration = Duration::from_secs(10);

struct StoppableProcess {
    killed: Arc<AtomicBool>,
}

impl Process for StoppableProcess {
    fn ended(&mut self) -> io::Result<bool> {
        Err(io::Error::other("still running"))
    }

    fn kill(&mut self) {
        self.killed.store(true, Ordering::SeqCst);
    }
}

fn stoppable_client(
    id: ClientId,
    events: std::sync::mpsc::Sender<(ClientId, Incoming)>,
    killed: Arc<AtomicBool>,
) -> Client {
    let ((stdout, stdin), server) = crate::testpipe::pipe_pair();
    let done = Arc::clone(&killed);
    thread::spawn(move || {
        while !done.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        drop(server);
    });
    Client::over(
        id,
        Started {
            stdout,
            stdin,
            stderr: None,
            process: Box::new(StoppableProcess { killed }),
        },
        "held-server",
        events,
        None,
    )
}

fn config(rust_command: &str) -> LspConfig {
    LspConfig::from_toml(&format!("[lsp.rust]\ncommand = [\"{rust_command}\"]")).unwrap()
}

thread_local! {
    static PROJECT_ROOT: tempfile::TempDir = tempfile::Builder::new()
        .prefix("robotou-lsp-")
        .tempdir()
        .unwrap();
}

/// A temporary project with a `Cargo.toml`, so rust files get that directory as their root.
fn project(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = PROJECT_ROOT.with(|root| {
        root.path()
            .join(format!("{name}-{}", NEXT.fetch_add(1, Ordering::Relaxed)))
    });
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
fn settings_change_is_announced_after_initialized_and_before_documents() {
    let (mut h, root) = harness("settings-announce", FakeOpts::default());
    h.manager
        .sync(open(&root.join("src").join("main.rs"), 1, ""));
    wait_running(&mut h.manager);
    let mut order = Vec::new();
    while order.last().map(String::as_str) != Some("textDocument/didOpen") {
        let message = expect_log(&h.log, |m| m.get("method").is_some());
        let method = message["method"].as_str().unwrap().to_string();
        if method == "workspace/didChangeConfiguration" {
            assert_eq!(message["params"], json!({ "settings": null }));
        }
        order.push(method);
    }
    assert_eq!(
        order,
        [
            "initialize",
            "initialized",
            "workspace/didChangeConfiguration",
            "textDocument/didOpen"
        ]
    );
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

/// Servers built on `vscode-languageserver` end when the `processId` they were given is not a
/// live process on their machine: a host's server gets none, as robotou's id means nothing there.
#[test]
fn only_a_server_here_is_given_robotous_process_id() {
    let root = project("process-id");
    let cache = project("process-id-cache");
    let (log_tx, here_log) = channel();
    let spawner = fake_spawner(FakeOpts::default(), log_tx, Arc::new(AtomicUsize::new(0)));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), spawner);
    manager.sync(open(&root.join("src").join("main.rs"), 1, ""));
    wait_running(&mut manager);
    let initialize = |log: &Receiver<Value>| {
        expect_log(log, |message| message["method"] == "initialize")["params"]["processId"].clone()
    };
    assert_eq!(initialize(&here_log), json!(std::process::id()));

    let local: crate::Spawner = Box::new(|_, _, _, _| panic!("remote files stay remote"));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), cache.clone(), local);
    let (log_tx, host_log) = channel();
    let remote = fake_spawner(FakeOpts::default(), log_tx, Arc::new(AtomicUsize::new(0)));
    manager.set_remote(cache.clone(), remote);
    manager.sync(open(&cache.join("src").join("main.rs"), 1, ""));
    wait_running(&mut manager);
    assert_eq!(initialize(&host_log), Value::Null);
}

#[test]
fn a_server_here_does_not_edit_the_copies_of_a_remote_workspace() {
    let root = project("edits-copies");
    let cache = project("edits-copies-cache");
    let file = root.join("src").join("main.rs");
    let uri = path_to_uri(&cache.join("src").join("main.rs")).unwrap();
    let edit = json!({"changes": {uri: [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "newText": "new"}]}});
    let opts = FakeOpts {
        canned: HashMap::from([
            ("applyEdit".to_string(), json!({"edit": edit.clone()})),
            ("textDocument/rename".to_string(), edit.clone()),
            (
                "textDocument/codeAction".to_string(),
                json!([{"title": "fix", "edit": edit}]),
            ),
        ]),
        ..FakeOpts::default()
    };
    let (log_tx, _log) = channel();
    let spawner = fake_spawner(opts.clone(), log_tx, Arc::new(AtomicUsize::new(0)));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root, spawner);
    manager.sync(open(&file, 1, "let old = 1;\n"));
    wait_running(&mut manager);
    let (log_tx, _remote_log) = channel();
    let remote = fake_spawner(opts, log_tx, Arc::new(AtomicUsize::new(0)));
    manager.set_remote(cache, remote);

    for kind in [
        LspCallKind::ExecuteCommand {
            command: "fix".into(),
            arguments: vec![],
        },
        LspCallKind::Rename {
            pos: LspPos::new(0, 4),
            new_name: "fresh".into(),
        },
        LspCallKind::CodeActions {
            range: LspRange::new(LspPos::new(0, 0), LspPos::new(0, 3)),
        },
    ] {
        manager.call(call(&file, 1, kind));
        let replies = collect(&mut manager, |all| {
            all.iter().any(
                |r| matches!(r, LspReply::Status { message } if message.contains("not applied")),
            )
        });
        assert!(!replies.iter().any(|r| matches!(
            r,
            LspReply::WorkspaceEdit { .. } | LspReply::CodeActions { .. }
        )));
    }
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
fn remote_install_status_binds_the_language_in_every_locale() {
    use robotou_core::i18n::{with_lang, Lang};

    for (lang, expected) in [
        (Lang::En, "installing the python server…"),
        (Lang::ZhCn, "正在安装 python 服务器…"),
    ] {
        with_lang(lang, || {
            let root = project(&format!("remote-install-status-{}", lang.code()));
            let remote = crate::RemoteInstaller {
                platform: crate::install::Platform::new("linux", "x86_64"),
                install: Arc::new(|_, _| Ok("/host/data/lsp/pyright/1.1.396".into())),
                resolve: Arc::new(|_, _, _| Ok(None)),
                uninstall: Arc::new(|_| Ok(())),
            };
            let mut manager = LspManager::with_spawner(
                LspConfig::defaults(),
                root.clone(),
                Box::new(|_, _, _, _| panic!("no local server")),
            );
            manager.set_remote_with_installer(
                root,
                Box::new(|_, _, _, _| panic!("installation does not launch a server")),
                Some(remote),
            );

            manager.install("python");
            assert!(manager.poll().iter().any(
                |reply| matches!(reply, LspReply::Status { message } if message.as_str() == expected)
            ));
        });
    }
}

#[test]
fn automatic_installs_wait_for_a_committed_target_and_do_not_cross_hosts() {
    let root = project("pending-install-target");
    let config = LspConfig::from_toml("[lsp]\ninstall = 'always'\n").unwrap();
    let mut manager = LspManager::new(config, root.clone());
    let (started, wait) = channel();
    for host in ["a", "b"] {
        let tx = started.clone();
        let remote = crate::RemoteInstaller {
            platform: crate::install::Platform::new("linux", "x86_64"),
            install: Arc::new(move |_, _| {
                tx.send(host).unwrap();
                Err("test only".into())
            }),
            resolve: Arc::new(|_, _, _| Ok(None)),
            uninstall: Arc::new(|_| unreachable!()),
        };
        let cache = root.join(host);
        manager.set_remote_with_installer(
            cache.clone(),
            Box::new(|_, _, _, _| unreachable!()),
            Some(remote),
        );
        manager.poll();
        assert!(manager.take_jobs().is_empty());
        manager.sync(open(&cache.join("main.py"), 1, "print(1)"));
        let start = std::time::Instant::now();
        while !manager.poll_with_install_target(false).iter().any(
            |reply| matches!(reply, LspReply::Status { message } if message.contains("not found")),
        ) {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(manager.take_jobs().is_empty());
    }
    manager.poll();
    assert_eq!(wait.recv_timeout(TIMEOUT).unwrap(), "b");
    assert_eq!(manager.take_jobs().len(), 1);
}

#[test]
fn remote_catalog_and_actions_never_fall_back_to_local_installations() {
    let data = tempfile::tempdir().unwrap();
    let exe =
        crate::install::installed_executable(data.path(), crate::install::spec("python").unwrap());
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"local").unwrap();
    let python = crate::install::spec("python").unwrap();
    fs::write(
        crate::install::install_dir(data.path(), python).join(".robotou-installed-v1"),
        python.server,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let state = |manager: &LspManager| {
        manager
            .catalog_in(Some(data.path()))
            .into_iter()
            .find(|(l, _, _)| l == "python")
            .unwrap()
            .2
    };
    let mut manager = LspManager::new(LspConfig::defaults(), project("catalog-offline"));
    assert_eq!(state(&manager), crate::CatalogState::Installed);
    manager.set_remote(
        project("host-offline"),
        Box::new(|_, _, _, _| panic!("not invoked")),
    );
    assert_eq!(state(&manager), crate::CatalogState::Unchecked);
    manager.install("python");
    assert!(manager.take_jobs().is_empty());
    assert!(manager
        .poll()
        .iter()
        .any(|reply| matches!(reply, LspReply::Error { message } if message.contains("host"))));
    assert!(manager.uninstall("python").is_err());
    manager.clear_remote();
    assert_eq!(state(&manager), crate::CatalogState::Installed);
}

#[test]
fn remote_install_completion_and_missing_questions_cannot_follow_a_host_switch() {
    let root = project("switch-while-installing");
    let (started, wait) = channel();
    let (finished, stopped) = channel();
    let remote = crate::RemoteInstaller {
        platform: crate::install::Platform::new("linux", "x86_64"),
        install: Arc::new(move |_, cancel| {
            started.send(()).unwrap();
            let until = std::time::Instant::now() + TIMEOUT;
            while !cancel.load(Ordering::Relaxed) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            finished.send(cancel.load(Ordering::Relaxed)).unwrap();
            Ok("/old/lsp".into())
        }),
        resolve: Arc::new(|_, _, _| Ok(None)),
        uninstall: Arc::new(|_| unreachable!()),
    };
    let mut manager = LspManager::new(LspConfig::defaults(), root.clone());
    for host in ["a", "b"] {
        let cache = root.join(host);
        manager.set_remote_with_installer(
            cache.clone(),
            Box::new(|_, _, _, _| unreachable!()),
            Some(remote.clone()),
        );
        if host == "b" {
            assert!(stopped.recv_timeout(TIMEOUT).unwrap());
            assert!(!manager.poll().iter().any(
                |reply| matches!(reply, LspReply::Status { message } if message.contains("/old/"))
            ));
        }
        manager.sync(open(&cache.join("main.py"), 1, "print(1)"));
        collect(&mut manager, |all| {
            all.iter().any(
                |r| matches!(r, LspReply::InstallQuestion { language, .. } if language == "python"),
            )
        });
        assert!(manager
            .catalog()
            .iter()
            .any(|(l, _, s)| l == "python" && *s == crate::CatalogState::Missing));
        if host == "a" {
            manager.install("python");
            wait.recv_timeout(TIMEOUT).unwrap();
        }
    }
}

#[test]
fn remote_missing_default_server_is_offered_and_installs_on_the_host() {
    let root = project("remote-install-question");
    let installs = Arc::new(AtomicUsize::new(0));
    let seen = installs.clone();
    let remote = crate::RemoteInstaller {
        platform: crate::install::Platform::new("linux", "x86_64"),
        install: Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok("/host/data/lsp/pyright/1.1.396".into())
        }),
        resolve: Arc::new(|_, _, _| Ok(None)),
        uninstall: Arc::new(|_| Ok(())),
    };
    let mut manager = LspManager::with_spawner(
        LspConfig::defaults(),
        root.clone(),
        Box::new(|_, _, _, _| panic!("no local server")),
    );
    manager.set_remote_with_installer(
        root.clone(),
        Box::new(|_, _, _, _| panic!("a missing host command must not be launched")),
        Some(remote),
    );
    let path = root.join("main.py");
    manager.sync(open(&path, 1, "print('hi')\n"));
    let start = std::time::Instant::now();
    let question = loop {
        let replies = manager.poll();
        if let Some(question) = replies
            .into_iter()
            .find(|reply| matches!(reply, LspReply::InstallQuestion { .. }))
        {
            break question;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(matches!(
        question,
        LspReply::InstallQuestion { ref language, .. } if language == "python"
    ));
    manager.answer_install("python", crate::InstallAnswer::Install);
    let start = std::time::Instant::now();
    while installs.load(Ordering::SeqCst) == 0 {
        manager.poll();
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(installs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_remote_server_that_exits_after_start_is_not_reported_as_missing() {
    let root = project("remote-exit-is-not-missing");
    let (log, _messages) = channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    let mut spawn = fake_spawner(
        FakeOpts {
            crash_on_hover: true,
            ..FakeOpts::default()
        },
        log,
        spawns,
    );
    let remote = crate::RemoteInstaller {
        platform: crate::install::Platform::new("linux", "x86_64"),
        install: Arc::new(|_, _| panic!("an exited server is not installed")),
        resolve: Arc::new(|_, command, _| Ok(Some(command.into()))),
        uninstall: Arc::new(|_| Ok(())),
    };
    let mut manager = LspManager::with_spawner(
        LspConfig::defaults(),
        root.clone(),
        Box::new(|_, _, _, _| panic!("remote files stay remote")),
    );
    manager.set_remote_with_installer(
        root.clone(),
        Box::new(move |id, argv, cwd, events| spawn(id, argv, cwd, events)),
        Some(remote),
    );
    let path = root.join("src/main.rs");
    manager.sync(open(&path, 1, "fn main() {}\n"));
    wait_running(&mut manager);
    manager.call(call(
        &path,
        1,
        LspCallKind::Hover {
            pos: LspPos::new(0, 0),
        },
    ));
    let replies = collect(&mut manager, |all| {
        all.iter().any(
            |reply| matches!(reply, LspReply::Status { message } if message.contains("stopped")),
        )
    });
    assert!(replies
        .iter()
        .all(|reply| !matches!(reply, LspReply::InstallQuestion { .. })));
}

#[test]
fn remote_installations_are_resolved_after_reopening_and_uninstalled_on_the_host() {
    let root = project("remote-persisted-install");
    let installed = Arc::new(AtomicBool::new(false));
    let uninstalls = Arc::new(AtomicUsize::new(0));
    let make_remote = || crate::RemoteInstaller {
        platform: crate::install::Platform::new("linux", "x86_64"),
        install: {
            let installed = Arc::clone(&installed);
            Arc::new(move |_, _| {
                installed.store(true, Ordering::SeqCst);
                Ok("/host/data/lsp/pyright/1.1.396".into())
            })
        },
        resolve: {
            let installed = Arc::clone(&installed);
            Arc::new(move |_, _, _| {
                Ok(installed.load(Ordering::SeqCst).then(|| {
                    "/host/data/lsp/pyright/1.1.396/node_modules/.bin/pyright-langserver".into()
                }))
            })
        },
        uninstall: {
            let installed = Arc::clone(&installed);
            let uninstalls = Arc::clone(&uninstalls);
            Arc::new(move |_| {
                uninstalls.fetch_add(1, Ordering::SeqCst);
                installed.store(false, Ordering::SeqCst);
                Ok(())
            })
        },
    };

    let (log, _messages) = channel();
    let mut spawn = fake_spawner(FakeOpts::default(), log, Arc::new(AtomicUsize::new(0)));
    let mut first = LspManager::with_spawner(
        LspConfig::defaults(),
        root.clone(),
        Box::new(|_, _, _, _| panic!("remote files stay remote")),
    );
    first.set_remote_with_installer(
        root.clone(),
        Box::new(move |id, argv, cwd, events| spawn(id, argv, cwd, events)),
        Some(make_remote()),
    );
    let path = root.join("main.py");
    first.sync(DocSync::Open {
        path: path.clone(),
        version: 1,
        text: "print('hi')\n".into(),
        language: "python".into(),
    });
    collect(&mut first, |all| {
        all.iter()
            .any(|reply| matches!(reply, LspReply::InstallQuestion { .. }))
    });
    first.answer_install("python", crate::InstallAnswer::Install);
    wait_running(&mut first);
    first.clear_remote();

    let (argv_tx, argv_rx) = channel();
    let (log, _messages) = channel();
    let mut spawn = fake_spawner(FakeOpts::default(), log, Arc::new(AtomicUsize::new(0)));
    let mut reopened = LspManager::with_spawner(
        LspConfig::defaults(),
        root.clone(),
        Box::new(|_, _, _, _| panic!("remote files stay remote")),
    );
    reopened.set_remote_with_installer(
        root.clone(),
        Box::new(move |id, argv, cwd, events| {
            argv_tx.send(argv.to_vec()).unwrap();
            spawn(id, argv, cwd, events)
        }),
        Some(make_remote()),
    );
    reopened.sync(DocSync::Open {
        path,
        version: 1,
        text: "print('again')\n".into(),
        language: "python".into(),
    });
    wait_running(&mut reopened);
    assert_eq!(
        argv_rx.recv_timeout(TIMEOUT).unwrap()[0],
        "/host/data/lsp/pyright/1.1.396/node_modules/.bin/pyright-langserver"
    );
    reopened.uninstall("python").unwrap();
    assert_eq!(uninstalls.load(Ordering::SeqCst), 1);
    assert!(!installed.load(Ordering::SeqCst));
}

#[test]
fn languages_sharing_one_package_install_once() {
    let root = project("shared-install");
    let installs = Arc::new(AtomicUsize::new(0));
    let seen = installs.clone();
    let remote = crate::RemoteInstaller {
        platform: crate::install::Platform::new("linux", "x86_64"),
        install: Arc::new(move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
            Ok("/host/data/lsp/vscode-langservers-extracted/4.10.0".into())
        }),
        resolve: Arc::new(|_, command, _| Ok(Some(command.into()))),
        uninstall: Arc::new(|_| Ok(())),
    };
    let mut manager = LspManager::with_spawner(
        LspConfig::defaults(),
        root.clone(),
        Box::new(|_, _, _, _| panic!("no local server")),
    );
    manager.set_remote_with_installer(
        root,
        Box::new(|_, _, _, _| Err(io::Error::from(io::ErrorKind::NotFound))),
        Some(remote),
    );
    manager.install("json");
    manager.install("html");
    let start = std::time::Instant::now();
    loop {
        let replies = manager.poll();
        if replies.iter().filter(|reply| matches!(reply, LspReply::Status { message } if message.contains("installed the"))).count() == 2 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(installs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_missing_default_server_is_offered_once_per_language() {
    let root = project("install-question-once");
    let spawner: crate::Spawner =
        Box::new(|_, _, _, _| Err(io::Error::new(io::ErrorKind::NotFound, "missing")));
    let mut manager = LspManager::with_spawner(LspConfig::defaults(), root.clone(), spawner);
    let path = root.join("src/main.rs");
    manager.sync(open(&path, 1, "fn main() {}\n"));
    let first = manager.poll();
    assert_eq!(
        first
            .iter()
            .filter(|reply| matches!(reply, LspReply::InstallQuestion { .. }))
            .count(),
        1
    );
    let key = manager.key_for_path(&path).unwrap();
    manager.restart(&key.0, &key.1);
    assert!(manager
        .poll()
        .iter()
        .all(|reply| !matches!(reply, LspReply::InstallQuestion { .. })));
}

#[cfg(unix)]
#[test]
fn catalog_reports_a_server_found_on_path_before_it_is_started() {
    use std::os::unix::fs::PermissionsExt as _;

    let _guard = crate::install::test_env_lock();
    let tools = tempfile::tempdir().unwrap();
    let program = tools.path().join("pyright-langserver");
    fs::write(&program, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let old = std::env::var_os("PATH");
    std::env::set_var("PATH", tools.path());
    let manager = LspManager::with_spawner(
        LspConfig::defaults(),
        project("catalog-path"),
        Box::new(|_, _, _, _| panic!("catalog does not start a server")),
    );
    // An empty data folder: a pyright installed by this machine's robotou must not count.
    let data = tempfile::tempdir().unwrap();
    let python = manager
        .catalog_in(Some(data.path()))
        .into_iter()
        .find(|(language, _, _)| language == "python")
        .unwrap();
    assert_eq!(python.2, crate::CatalogState::Found);
    match old {
        Some(path) => std::env::set_var("PATH", path),
        None => std::env::remove_var("PATH"),
    }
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
    h.manager
        .sync(open(&root.join("README.unknown"), 1, "# hi"));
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
fn remote_recovery_starts_a_server_deferred_while_connecting() {
    let root = project("deferred-remote-recovery");
    let local: crate::Spawner = Box::new(|_, _, _, _| panic!("remote files stay remote"));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), local);
    let ready = Arc::new(AtomicBool::new(false));
    let spawns = Arc::new(AtomicUsize::new(0));
    let (log, messages) = channel();
    let mut spawn = fake_spawner(FakeOpts::default(), log, Arc::clone(&spawns));
    manager.set_remote(
        root.clone(),
        Box::new({
            let ready = Arc::clone(&ready);
            move |id, argv, cwd, events| {
                if !ready.load(Ordering::SeqCst) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "connecting",
                    ));
                }
                spawn(id, argv, cwd, events)
            }
        }),
    );
    let file = root.join("src/main.rs");
    manager.sync(open(&file, 1, "// kept unsaved text\n"));
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    let since = Instant::now();
    while !manager.status().is_empty() {
        manager.poll();
        assert!(since.elapsed() < TIMEOUT, "the start was not deferred");
        thread::sleep(Duration::from_millis(5));
    }

    ready.store(true, Ordering::SeqCst);
    manager.recover_remote();
    wait_running(&mut manager);
    assert_eq!(
        spawns.load(Ordering::SeqCst),
        1,
        "the deferred server was not started"
    );
    let opened = expect_log(&messages, method_is("textDocument/didOpen"));
    assert_eq!(
        opened["params"]["textDocument"]["text"],
        "// kept unsaved text\n"
    );
    manager.shutdown_all();
}

#[test]
fn recovery_during_a_remote_start_is_not_lost_when_it_finishes() {
    let root = project("recovery-during-remote-start");
    let local: crate::Spawner = Box::new(|_, _, _, _| panic!("remote files stay remote"));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), local);
    let (entered, started) = channel();
    let (release, wait) = channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    let (log, _messages) = channel();
    let mut spawn = fake_spawner(FakeOpts::default(), log, Arc::clone(&spawns));
    let mut first = true;
    manager.set_remote(
        root.clone(),
        Box::new(move |id, argv, cwd, events| {
            if first {
                first = false;
                entered.send(()).unwrap();
                wait.recv().unwrap();
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "connecting"));
            }
            spawn(id, argv, cwd, events)
        }),
    );
    manager.sync(open(&root.join("src/main.rs"), 1, "fn main() {}\n"));
    started.recv_timeout(TIMEOUT).unwrap();

    // This is the only notice for the connection that became ready.
    manager.recover_remote();
    release.send(()).unwrap();
    let since = Instant::now();
    while spawns.load(Ordering::SeqCst) == 0 {
        manager.poll();
        assert!(
            since.elapsed() < Duration::from_secs(1),
            "the recovered connection was forgotten"
        );
        thread::sleep(Duration::from_millis(2));
    }
    wait_running(&mut manager);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    manager.shutdown_all();
}

#[test]
fn a_start_whose_connection_ended_is_tried_again_once_it_is_back() {
    let root = project("remote-start-lost-connection");
    let local: crate::Spawner = Box::new(|_, _, _, _| panic!("remote files stay remote"));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), local);
    let spawns = Arc::new(AtomicUsize::new(0));
    let (log, _messages) = channel();
    let mut spawn = fake_spawner(FakeOpts::default(), log, Arc::clone(&spawns));
    let mut first = true;
    manager.set_remote(
        root.clone(),
        Box::new(move |id, argv, cwd, events| {
            if std::mem::take(&mut first) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the server went",
                ));
            }
            spawn(id, argv, cwd, events)
        }),
    );
    manager.sync(open(&root.join("src/main.rs"), 1, "fn main() {}\n"));
    let since = Instant::now();
    while manager.poll().is_empty() {
        assert!(since.elapsed() < TIMEOUT, "the failed start was not told");
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
    manager.recover_remote();
    wait_running(&mut manager);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    manager.shutdown_all();
}

#[test]
fn a_held_remote_start_does_not_block_poll_and_opens_the_latest_document() {
    let root = project("held-remote-start");
    let local: crate::Spawner = Box::new(|_, _, _, _| panic!("remote files stay remote"));
    let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), local);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let entered = Arc::new(AtomicBool::new(false));
    let spawns = Arc::new(AtomicUsize::new(0));
    let (log, messages) = channel();
    let mut spawn = fake_spawner(FakeOpts::default(), log, Arc::clone(&spawns));
    manager.set_remote(
        root.clone(),
        Box::new({
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            move |id, argv, cwd, events| {
                entered.store(true, Ordering::SeqCst);
                let (ready, changed) = &*gate;
                let mut ready = ready.lock().unwrap();
                while !*ready {
                    ready = changed.wait(ready).unwrap();
                }
                spawn(id, argv, cwd, events)
            }
        }),
    );
    let file = root.join("src/main.rs");
    manager.sync(open(&file, 1, "old\n"));
    while !entered.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1));
    }
    manager.sync(DocSync::Change {
        path: file.clone(),
        version: 2,
        changes: vec![(None, "changed\n".into())],
    });
    manager.sync(DocSync::Close { path: file.clone() });
    manager.sync(open(&file, 3, "latest\n"));
    assert_eq!(manager.status()[0].state, ServerState::Starting);
    for _ in 0..5 {
        let started = Instant::now();
        manager.poll();
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    wait_running(&mut manager);
    let mut before_open = Vec::new();
    let opened = loop {
        let message = messages.recv_timeout(TIMEOUT).unwrap();
        if method_is("textDocument/didOpen")(&message) {
            break message;
        }
        before_open.push(message);
    };
    assert_eq!(opened["params"]["textDocument"]["version"], 3);
    assert_eq!(opened["params"]["textDocument"]["text"], "latest\n");
    assert!(before_open.iter().all(|message| {
        !matches!(
            message.get("method").and_then(Value::as_str),
            Some("textDocument/didChange" | "textDocument/didClose")
        )
    }));
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    manager.shutdown_all();
}

#[test]
fn cancelling_a_remote_start_stops_its_late_process() {
    for action in ["clear", "restart", "new workspace"] {
        let root = project(&format!("cancel-remote-start-{action}"));
        let local: crate::Spawner = Box::new(|_, _, _, _| panic!("remote files stay remote"));
        let mut manager = LspManager::with_spawner(config("rust-analyzer"), root.clone(), local);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let killed = Arc::new(AtomicBool::new(false));
        manager.set_remote(
            root.clone(),
            Box::new({
                let release = Arc::clone(&release);
                let entered = Arc::clone(&entered);
                let calls = Arc::clone(&calls);
                let killed = Arc::clone(&killed);
                move |id, _, _, events| {
                    if calls.fetch_add(1, Ordering::SeqCst) > 0 {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, "connecting"));
                    }
                    entered.store(true, Ordering::SeqCst);
                    let (ready, changed) = &*release;
                    let mut ready = ready.lock().unwrap();
                    while !*ready {
                        ready = changed.wait(ready).unwrap();
                    }
                    Ok(stoppable_client(id, events, Arc::clone(&killed)))
                }
            }),
        );
        manager.sync(open(&root.join("src/main.rs"), 1, "fn main() {}\n"));
        while !entered.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        match action {
            "clear" => manager.clear_remote(),
            "restart" => manager.restart("rust", &root),
            "new workspace" => manager.set_remote(
                project("replacement-remote-start"),
                Box::new(|_, _, _, _| Err(io::Error::other("unused"))),
            ),
            _ => unreachable!(),
        }
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let since = Instant::now();
        while !killed.load(Ordering::SeqCst) {
            manager.poll();
            assert!(
                since.elapsed() < TIMEOUT,
                "{action} left the process running"
            );
            thread::sleep(Duration::from_millis(2));
        }
        manager.shutdown_all();
    }
}

#[test]
fn remote_recovery_restarts_only_the_failed_server() {
    let root = project("selective-remote-recovery");
    let config = LspConfig::from_toml(
        "[lsp.rust]\ncommand = [\"rust-analyzer\"]\n\
         [lsp.python]\ncommand = [\"pylsp\"]",
    )
    .unwrap();
    let local: crate::Spawner = Box::new(|_, _, _, _| panic!("remote files stay remote"));
    let mut manager = LspManager::with_spawner(config, root.clone(), local);
    let (log, _messages) = channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    manager.set_remote(
        root.clone(),
        fake_spawner(
            FakeOpts {
                crash_on_hover: true,
                ..FakeOpts::default()
            },
            log,
            Arc::clone(&spawns),
        ),
    );
    let rust = root.join("src/main.rs");
    let python = root.join("src/main.py");
    manager.sync(open(&rust, 1, "fn main() {}\n"));
    manager.sync(DocSync::Open {
        path: python,
        version: 1,
        text: "print('ok')\n".into(),
        language: "python".into(),
    });
    let since = Instant::now();
    while manager
        .status()
        .iter()
        .filter(|status| status.state == ServerState::Running)
        .count()
        != 2
    {
        manager.poll();
        assert!(since.elapsed() < TIMEOUT, "servers never became ready");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(spawns.load(Ordering::SeqCst), 2);

    manager.call(call(
        &rust,
        1,
        LspCallKind::Hover {
            pos: LspPos::new(0, 0),
        },
    ));
    let since = Instant::now();
    loop {
        manager.poll();
        if manager.status().iter().any(|status| {
            status.language == "rust" && matches!(status.state, ServerState::Failed(_))
        }) {
            break;
        }
        assert!(since.elapsed() < TIMEOUT, "the server did not fail");
        thread::sleep(Duration::from_millis(5));
    }
    manager.recover_remote();
    assert!(manager
        .status()
        .iter()
        .any(|status| status.language == "python" && status.state == ServerState::Running));
    let since = Instant::now();
    while !manager
        .status()
        .iter()
        .all(|status| status.state == ServerState::Running)
    {
        manager.poll();
        assert!(
            since.elapsed() < TIMEOUT,
            "the failed server did not recover"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        spawns.load(Ordering::SeqCst),
        3,
        "the healthy server restarted"
    );
    manager.shutdown_all();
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

#[cfg(unix)]
#[test]
fn a_remote_workspace_gets_its_own_server_seeing_host_paths() {
    use crate::testing::fake_spawner_mapped;
    use crate::UriMap;

    let opts = FakeOpts {
        diagnostic: Some((0, 0, 0, 2)),
        ..FakeOpts::default()
    };
    let (mut h, local_root) = harness("remote-local", opts.clone());
    // The cache of a remote workspace: no Cargo.toml in it, since files are fetched on demand.
    let cache = project("remote-cache");
    fs::remove_file(cache.join("Cargo.toml")).unwrap();
    let (remote_log_tx, remote_log) = channel();
    let remote_spawns = Arc::new(AtomicUsize::new(0));
    let map = Arc::new(UriMap::new(&cache, "/srv/project").unwrap());
    h.manager.set_remote(
        cache.clone(),
        fake_spawner_mapped(opts, remote_log_tx, remote_spawns.clone(), map),
    );

    let file = cache.join("src").join("lib.rs");
    assert_eq!(
        h.manager.key_for_path(&file),
        Some(("rust".into(), cache.clone())),
        "the cache root is the project root"
    );
    h.manager.sync(open(&file, 1, "fn f() {}\n"));
    wait_running(&mut h.manager);
    let init = expect_log(&remote_log, method_is("initialize"));
    assert_eq!(init["params"]["rootUri"], "file:///srv/project");
    let opened = expect_log(&remote_log, method_is("textDocument/didOpen"));
    assert_eq!(
        opened["params"]["textDocument"]["uri"], "file:///srv/project/src/lib.rs",
        "the server on the host sees the host's path"
    );
    let replies = collect(&mut h.manager, |all| {
        all.iter()
            .any(|r| matches!(r, LspReply::Diagnostics { .. }))
    });
    let path = replies.iter().find_map(|r| match r {
        LspReply::Diagnostics { path, .. } => Some(path.clone()),
        _ => None,
    });
    assert_eq!(
        path,
        Some(file.clone()),
        "and its answers name the cached copy"
    );
    assert_eq!(remote_spawns.load(Ordering::SeqCst), 1);
    assert_eq!(h.spawns.load(Ordering::SeqCst), 0, "no local server for it");

    // A local file still goes to a local server.
    h.manager.sync(open(
        &local_root.join("src").join("main.rs"),
        1,
        "fn main() {}\n",
    ));
    expect_log(&h.log, method_is("initialize"));
    assert_eq!(h.spawns.load(Ordering::SeqCst), 1);

    // Closing the remote workspace stops its server and forgets its files.
    h.manager.clear_remote();
    assert!(h.manager.status().iter().all(|status| status.root != cache));
    let _ = fs::remove_dir_all(&cache);
}

#[test]
fn trigger_characters_are_read_and_long_ones_dropped() {
    let result = serde_json::json!({"capabilities": {
        "completionProvider": {"triggerCharacters": [".", "::", "'"]},
        "signatureHelpProvider": {"triggerCharacters": ["("], "retriggerCharacters": [","]}
    }});
    assert_eq!(
        crate::translate::triggers(&result),
        (vec!['.', '\''], vec!['('], vec![','])
    );
    assert_eq!(
        crate::translate::triggers(&serde_json::json!({"capabilities": {}})),
        (vec![], vec![], vec![])
    );
}

#[test]
fn a_started_server_tells_its_trigger_characters() {
    let (mut h, root) = harness("triggers", FakeOpts::default());
    h.manager
        .sync(open(&root.join("src").join("main.rs"), 1, "fn main() {}\n"));
    let replies = wait_running(&mut h.manager);
    assert!(
        replies.contains(&LspReply::Triggers {
            language: "rust".into(),
            completion: vec!['.', '$'],
            signature: vec!['(', '<'],
            signature_retrigger: vec![','],
        }),
        "{replies:?}"
    );
}

#[test]
fn completion_items_say_whether_they_are_snippets() {
    let call = LspCall {
        path: PathBuf::from("/p/a.rs"),
        version: 1,
        kind: LspCallKind::Completion {
            pos: LspPos::new(0, 2),
            trigger: None,
        },
    };
    let answer = json!([
        {"label": "f", "insertText": "f(${1:x})$0", "insertTextFormat": 2},
        {"label": "$HOME", "insertText": "$HOME", "insertTextFormat": 1},
        {"label": "g"}
    ]);
    let text_of = |_: &Path| Some(std::borrow::Cow::Borrowed("ab\n"));
    let reply = crate::translate::reply_for(&call, answer, crate::Encoding::Utf16, &text_of)
        .unwrap()
        .unwrap();
    let LspReply::Completion { items, .. } = reply else {
        panic!("{reply:?}")
    };
    let flags: Vec<(String, bool)> = items
        .iter()
        .map(|i| (i.insert.text.clone(), i.snippet))
        .collect();
    assert_eq!(
        flags,
        [
            ("f(${1:x})$0".to_string(), true),
            ("$HOME".to_string(), false),
            ("g".to_string(), false)
        ]
    );
    // And robotou tells servers it takes snippets.
    let params = crate::translate::initialize_params(Path::new("/p"), Some(1));
    assert_eq!(
        params["capabilities"]["textDocument"]["completion"]["completionItem"]["snippetSupport"],
        true
    );
}

#[test]
fn document_symbols_are_flattened_in_order_with_their_containers() {
    let call = LspCall {
        path: PathBuf::from("/p/a.rs"),
        version: 1,
        kind: LspCallKind::Symbols,
    };
    let range = |line: u32, start: u32, end: u32| json!({"start": {"line": line, "character": start}, "end": {"line": line, "character": end}});
    // Nested, given out of order: `main` after `App`, whose `new` is inside it.
    let answer = json!([
        {"name": "main", "kind": 12, "range": range(9, 0, 20), "selectionRange": range(9, 3, 7)},
        {"name": "App", "kind": 23, "range": range(0, 0, 40), "selectionRange": range(0, 7, 10),
         "children": [
            {"name": "new", "kind": 6, "range": range(2, 4, 30), "selectionRange": range(2, 11, 14)}
         ]}
    ]);
    let text_of = |_: &Path| None;
    let reply = crate::translate::reply_for(&call, answer, crate::Encoding::Utf16, &text_of)
        .unwrap()
        .unwrap();
    let LspReply::Symbols { items, .. } = reply else {
        panic!("{reply:?}")
    };
    let got: Vec<(String, String, u32, String)> = items
        .into_iter()
        .map(|s| (s.name, s.kind, s.pos.line, s.container))
        .collect();
    assert_eq!(
        got,
        [
            ("App".into(), "struct".into(), 0, String::new()),
            ("new".into(), "method".into(), 2, "App".into()),
            ("main".into(), "function".into(), 9, String::new()),
        ]
    );

    // The flat form, with its container names, sorted by position.
    let answer = json!([
        {"name": "b", "kind": 13, "location": {"uri": "file:///p/a.rs", "range": range(5, 0, 1)}},
        {"name": "a", "kind": 12, "location": {"uri": "file:///p/a.rs", "range": range(1, 0, 1)},
         "containerName": "m"}
    ]);
    let reply = crate::translate::reply_for(&call, answer, crate::Encoding::Utf16, &text_of)
        .unwrap()
        .unwrap();
    let LspReply::Symbols { items, .. } = reply else {
        panic!("{reply:?}")
    };
    let names: Vec<(&str, &str)> = items
        .iter()
        .map(|s| (s.name.as_str(), s.container.as_str()))
        .collect();
    assert_eq!(names, [("a", "m"), ("b", "")]);
}

#[test]
fn old_ssh_host_uses_the_embedded_jx_buffer_server_and_keeps_pending_calls() {
    let root = project("jx-old-host");
    let (tx, log) = channel();
    let mut fake = fake_spawner(FakeOpts::default(), tx, Arc::new(AtomicUsize::new(0)));
    let mut manager = LspManager::with_spawner(
        LspConfig::defaults(),
        root.clone(),
        Box::new(move |id, argv, cwd, events| {
            assert_eq!(Path::new(&argv[0]), std::env::current_exe().unwrap());
            assert_eq!(&argv[1..], ["jx-lsp", "--stdio", "--buffer-only"]);
            fake(id, argv, cwd, events)
        }),
    );
    manager.set_remote_with_installer(
        root.clone(),
        Box::new(|_, _, _, _| panic!("no host executable")),
        Some(crate::RemoteInstaller {
            platform: crate::install::Platform::new("linux", "x86_64"),
            install: Arc::new(|_, _| unreachable!()),
            resolve: Arc::new(|_, _, _| Ok(None)),
            uninstall: Arc::new(|_| unreachable!()),
        }),
    );
    let path = root.join("example.jx");
    manager.sync(DocSync::Open {
        path: path.clone(),
        version: 1,
        language: "jx".into(),
        text: "JSON.".into(),
    });
    manager.call(LspCall {
        path,
        version: 1,
        kind: LspCallKind::Completion {
            pos: LspPos::new(0, 5),
            trigger: Some('.'),
        },
    });
    wait_running(&mut manager);
    assert!(manager.local_buffer_only("jx"));
    while log.recv_timeout(TIMEOUT).unwrap()["method"] != "textDocument/completion" {}
    manager.clear_remote();
    assert!(!manager.local_buffer_only("jx"));
}

#[test]
fn jx_remote_uses_the_host_executable_and_honors_overrides() {
    for (config, expected, builtin) in [
        (
            LspConfig::defaults(),
            vec!["/host/robotou", "jx-lsp", "--stdio"],
            true,
        ),
        (
            LspConfig::from_toml("[lsp.jx]\ncommand = ['custom-jx', '--stdio']").unwrap(),
            vec!["/host/custom-jx", "--stdio"],
            false,
        ),
    ] {
        let root = project("remote-jx");
        let mut manager = LspManager::with_spawner(
            config,
            root.clone(),
            Box::new(|_, _, _, _| panic!("must start on the host")),
        );
        let (tx, rx) = channel();
        let remote = crate::RemoteInstaller {
            platform: crate::install::Platform::new("linux", "x86_64"),
            install: Arc::new(|_, _| panic!("JX needs no install")),
            resolve: Arc::new(move |language, command, private| {
                assert_eq!(language, "jx");
                assert_eq!(private, builtin);
                Ok(Some(format!("/host/{command}")))
            }),
            uninstall: Arc::new(|_| unreachable!()),
        };
        manager.set_remote_with_installer(
            root.clone(),
            Box::new(move |_, argv, _, _| {
                tx.send(argv.to_vec()).unwrap();
                Err(io::ErrorKind::Interrupted.into())
            }),
            Some(remote),
        );
        manager.sync(DocSync::Open {
            path: root.join("main.jx"),
            version: 1,
            language: "jx".into(),
            text: "print(42)".into(),
        });
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), expected);
    }
}
