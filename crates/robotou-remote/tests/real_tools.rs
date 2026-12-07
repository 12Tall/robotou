//! A real language server and a real debug adapter started through robotou's server (M8-4b),
//! as a remote workspace starts them on its host: here the server runs in this process and the
//! "host" is this machine. Ignored by default: needs `rust-analyzer` on the login shell's PATH
//! (and, on Linux, `gdb` 14 or later for `gdb_answers_through_the_server`).

use std::io::BufReader;
use std::time::Duration;

use robotou_lsp::framing::{read_message, write_message};
use robotou_remote::server_files::Link;
use robotou_remote::HostLink;
use robotou_server::{Client, Place};
use serde_json::json;

fn server() -> (tempfile::TempDir, HostLink) {
    let run = tempfile::tempdir().unwrap();
    let place = Place::at(run.path().join("run"));
    let (ready, started) = std::sync::mpsc::channel();
    let at = place.clone();
    std::thread::spawn(move || {
        robotou_server::daemon::serve(&at, Duration::from_secs(600), move || {
            let _ = ready.send(());
        })
    });
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    let link = HostLink::new(move || Client::connect(&place).map(Link::client));
    link.client().unwrap();
    (run, link)
}

#[test]
fn the_server_helper_returns_a_ready_link() {
    let (_run, link) = server();
    link.try_client().unwrap();
}

/// The root as SFTP names it (`/C:/…` on Windows).
fn sftp_root(dir: &std::path::Path) -> String {
    let path = dir.to_string_lossy().replace('\\', "/");
    if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    }
}

#[test]
#[ignore = "needs rust-analyzer"]
fn rust_analyzer_answers_through_the_server() {
    let (_run, link) = server();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(project.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let root = sftp_root(project.path());
    let argv = ["rust-analyzer".to_string()];
    let started =
        robotou_remote::server_process::start_on_host(&link, &argv, &root, cfg!(windows)).unwrap();
    let (mut stdin, mut process) = (started.stdin, started.process);
    let mut stdout = BufReader::new(started.stdout);
    let uri = url::Url::from_directory_path(project.path()).unwrap();
    write_message(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"processId": null, "rootUri": uri.as_str(), "capabilities": {}}}),
    )
    .unwrap();
    let answer = loop {
        let message = read_message(&mut stdout).unwrap().expect("an answer");
        if message["id"] == 1 {
            break message;
        }
    };
    assert!(answer["result"]["capabilities"].is_object(), "{answer}");
    write_message(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown"}),
    )
    .unwrap();
    write_message(&mut stdin, &json!({"jsonrpc": "2.0", "method": "exit"})).unwrap();
    drop(stdin);
    // Read to the end: the server's channel closes when rust-analyzer has gone.
    while read_message(&mut stdout).ok().flatten().is_some() {}
    assert!(process.ended().unwrap());
}

#[test]
#[ignore = "needs gdb 14 or later"]
fn gdb_answers_through_the_server() {
    let (_run, link) = server();
    let project = tempfile::tempdir().unwrap();
    let root = sftp_root(project.path());
    let argv = ["gdb", "-q", "-i", "dap"].map(String::from);
    let started =
        robotou_remote::server_process::start_on_host(&link, &argv, &root, cfg!(windows)).unwrap();
    let (mut stdin, mut process) = (started.stdin, started.process);
    let mut stdout = BufReader::new(started.stdout);
    write_message(
        &mut stdin,
        &json!({"seq": 1, "type": "request", "command": "initialize",
                "arguments": {"adapterID": "robotou"}}),
    )
    .unwrap();
    let answer = loop {
        let message = read_message(&mut stdout).unwrap().expect("an answer");
        if message["type"] == "response" {
            break message;
        }
    };
    assert_eq!(answer["success"], true, "{answer}");
    // Stopped from here, as robotou stops an adapter that does not leave.
    process.kill();
    while read_message(&mut stdout).ok().flatten().is_some() {}
    assert!(process.ended().unwrap());
}
