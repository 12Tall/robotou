//! Drive the shipped executable over the same framed transport as the editor.
use robotou_lsp::convert::path_to_uri;
use robotou_lsp::framing::{read_message, write_message};
use serde_json::{json, Value};
use std::io::BufReader;
use std::process::{Command, Stdio};

#[test]
fn embedded_jx_understands_module_overlays_and_unopened_consumers() {
    check_server(false)
}

#[test]
fn ssh_fallback_completes_jx_without_resolving_client_files() {
    check_server(true)
}

fn check_server(buffer_only: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let file = root.join("应用.jx");
    let lib = root.join("lib.jx");
    let other = root.join("other.jx");
    let uri = path_to_uri(&file).unwrap();
    let dep = path_to_uri(&lib).unwrap();
    let consumer = path_to_uri(&other).unwrap();
    std::fs::write(&lib, "export fn twice(n:i32):i32 => n+n").unwrap();
    std::fs::write(&other, "import { twice } from './lib'\nprint(twice(1))").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_robotou"));
    command.args(["jx-lsp", "--stdio"]);
    if buffer_only {
        command.arg("--buffer-only");
    }
    let mut child = command
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut id = 0;
    let mut send = |method: &str, params: Value| {
        let mut msg = json!({"jsonrpc":"2.0","method":method,"params":params});
        let notify = matches!(
            method,
            "initialized" | "exit" | "textDocument/didOpen" | "textDocument/didChange"
        );
        id += 1;
        if !notify {
            msg["id"] = json!(id);
        }
        write_message(&mut input, &msg).unwrap();
        if notify {
            return Value::Null;
        }
        let mut diagnostics = vec![];
        loop {
            let reply = read_message(&mut output).unwrap().expect("server closed");
            if reply["method"] == "textDocument/publishDiagnostics" {
                diagnostics.push(reply["params"].clone());
                continue;
            }
            assert_eq!(reply["id"], id, "{reply}");
            assert!(reply.get("error").is_none(), "{reply}");
            return json!({"answer":reply["result"], "diagnostics":diagnostics});
        }
    };
    let init = send(
        "initialize",
        json!({"rootUri":path_to_uri(&root),"capabilities":{}}),
    );
    assert_eq!(init["answer"]["serverInfo"]["name"], "jx-lsp");
    send("initialized", json!({}));
    let open = |uri: &str, text: &str| json!({"textDocument":{"uri":uri,"languageId":"jx","version":1,"text":text}});
    let change = |version: u32, text: &str| json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":text}]});
    let pos = |uri: &str, line: u32, character: u32| json!({"textDocument":{"uri":uri},"position":{"line":line,"character":character}});
    send(
        "textDocument/didOpen",
        open(
            &uri,
            "import { twice as double } from './lib'\nprint('🙂', double(3))",
        ),
    );
    let definition = send("textDocument/definition", pos(&uri, 1, 14));
    if buffer_only {
        assert!(!definition.to_string().contains(&dep), "{definition}");
        send("textDocument/didChange", change(2, "JSON."));
        let reply = send("textDocument/completion", pos(&uri, 0, 5));
        assert!(reply["answer"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "stringify"));
        send("shutdown", Value::Null);
        send("exit", Value::Null);
        assert!(child.wait().unwrap().success());
        return;
    }
    assert_eq!(definition["answer"]["uri"], dep, "{definition}");
    assert_eq!(definition["diagnostics"][0]["diagnostics"], json!([]));
    send("textDocument/didOpen",open(&dep,"/// unsaved\nexport fn twice(n:i32):i32 => n+n\nexport fn triple(n) => n*3\nfn hidden() => 1"));
    let hover = send("textDocument/hover", pos(&uri, 1, 14));
    assert!(hover["answer"].to_string().contains("unsaved"), "{hover}");
    let refs = send("textDocument/references", pos(&dep, 1, 11));
    assert!(
        refs["answer"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["uri"] == consumer),
        "{refs}"
    );
    let mut rename = pos(&dep, 1, 11);
    rename["newName"] = json!("doubled");
    let edits = send("textDocument/rename", rename);
    let changes = &edits["answer"]["changes"];
    assert_eq!(changes[&consumer].as_array().unwrap().len(), 2);
    assert_eq!(changes[&uri].as_array().unwrap().len(), 1);
    assert_eq!(changes[&dep][0]["newText"], "doubled");
    assert!(std::fs::read_to_string(other).unwrap().contains("twice(1)"));
    for (version, text, column, label) in [
        (2, "import {  } from './lib'", 9, "triple"),
        (3, "import { twice } from './'", 25, "./lib.jx"),
        (4, "JSON.", 5, "stringify"),
        (5, "const item = { name: 1 }\nitem.", 5, "name"),
        (6, "print(sqr)", 9, "sqrt"),
    ] {
        send("textDocument/didChange", change(version, text));
        let reply = send(
            "textDocument/completion",
            pos(&uri, u32::from(text.contains('\n')), column),
        );
        let items = reply["answer"].as_array().unwrap();
        let item = items
            .iter()
            .find(|i| i["label"] == label)
            .unwrap_or_else(|| panic!("{label} missing from {reply}"));
        if version == 2 {
            assert!(!items.iter().any(|i| i["label"] == "hidden"));
        }
        if version == 6 {
            assert!(item["additionalTextEdits"][0]["newText"]
                .as_str()
                .unwrap()
                .contains("std.math"));
        }
    }
    send(
        "textDocument/didChange",
        change(7, "fn add(x,y)=>x+y\nprint(add(1,2))"),
    );
    assert!(
        send("textDocument/signatureHelp", pos(&uri, 1, 12))["answer"]
            .to_string()
            .contains("add")
    );
    assert!(
        send("textDocument/documentSymbol", pos(&uri, 0, 0))["answer"]
            .to_string()
            .contains("add")
    );
    assert!(send("textDocument/formatting", pos(&uri, 0, 0))["answer"][0]["newText"].is_string());
    send("textDocument/didChange", change(8, "let x ="));
    let response = send("textDocument/semanticTokens/full", pos(&uri, 0, 0));
    assert_eq!(response["diagnostics"][0]["diagnostics"][0]["severity"], 1);
    assert!(response["answer"]["data"].as_array().unwrap().len() >= 5);
    send("shutdown", Value::Null);
    send("exit", Value::Null);
    assert!(child.wait().unwrap().success());
}
