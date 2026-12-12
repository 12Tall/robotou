//! Acceptance tests against real language servers. They are ignored by default because they need
//! the servers on PATH and take several seconds; CI installs the servers and runs them with
//! `cargo test -p robotou-lsp --test real_servers -- --ignored`.

use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::{DocSync, LspCall, LspCallKind, LspPos, LspReply, Severity};
use robotou_lsp::{LspConfig, LspManager};

/// A fresh, empty directory for one test.
fn scratch_dir(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("robotou-lsp-{name}-"))
        .tempdir()
        .unwrap()
}

fn open(manager: &mut LspManager, path: &Path, text: &str, language: &str) {
    manager.sync(DocSync::Open {
        path: path.to_path_buf(),
        version: 1,
        text: text.into(),
        language: language.into(),
    });
}

/// Polls `manager` until `done` holds for the replies seen so far, calling `tick` before each
/// poll (to resend a request a still-indexing server answered empty). Returns whether `done`
/// held within `timeout`, together with every reply, for the failure message.
fn wait_for(
    manager: &mut LspManager,
    timeout: Duration,
    mut tick: impl FnMut(&mut LspManager),
    done: impl Fn(&[LspReply]) -> bool,
) -> (bool, Vec<LspReply>) {
    let start = Instant::now();
    let mut seen = Vec::new();
    while start.elapsed() < timeout {
        tick(manager);
        seen.extend(manager.poll());
        if done(&seen) {
            return (true, seen);
        }
        thread::sleep(Duration::from_millis(50));
    }
    (false, seen)
}

#[test]
#[ignore = "needs pyright-langserver on PATH"]
fn pyright_reports_a_type_error() {
    let dir = scratch_dir("pyright");
    let file = dir.path().join("x.py");
    let text = "x: int = \"a\"\n";
    fs::write(&file, text).unwrap();
    let mut manager = LspManager::new(LspConfig::defaults(), dir.path().to_path_buf());
    open(&mut manager, &file, text, "python");

    let (found, seen) = wait_for(
        &mut manager,
        Duration::from_secs(30),
        |_| {},
        |seen| {
            seen.iter().any(|reply| {
                matches!(reply, LspReply::Diagnostics { items, .. }
                    if items.iter().any(|d| d.severity == Severity::Error))
            })
        },
    );
    let status = manager.status();
    manager.shutdown_all();
    assert!(
        found,
        "no error diagnostic within 30 s; status: {status:?}; replies: {seen:?}"
    );
}

#[test]
#[ignore = "needs rust-analyzer on PATH"]
fn rust_analyzer_hovers_a_function_signature() {
    let dir = scratch_dir("rust-analyzer");
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"hover_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    let file = dir.path().join("src").join("main.rs");
    let text = "fn answer() -> i32 {\n    42\n}\n\nfn main() {\n    let _ = answer();\n}\n";
    fs::write(&file, text).unwrap();
    let mut manager = LspManager::new(LspConfig::defaults(), dir.path().to_path_buf());
    open(&mut manager, &file, text, "rust");

    // The `answer` in `let _ = answer();`. A server that is still loading the workspace answers
    // hover with nothing, so the request is repeated until it has the signature.
    let hover = LspCall {
        path: file.clone(),
        version: 1,
        kind: LspCallKind::Hover {
            pos: LspPos::new(5, 13),
        },
    };
    let mut last_sent: Option<Instant> = None;
    let (found, seen) = wait_for(
        &mut manager,
        Duration::from_secs(120),
        |manager| {
            if last_sent.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                manager.call(hover.clone());
                last_sent = Some(Instant::now());
            }
        },
        |seen| {
            seen.iter().any(|reply| {
                matches!(reply, LspReply::Hover { text, .. } if text.contains("fn answer() -> i32"))
            })
        },
    );
    let status = manager.status();
    manager.shutdown_all();
    assert!(
        found,
        "no hover with the signature within 120 s; status: {status:?}; replies: {seen:?}"
    );
    // It declared its trigger characters when it started: `.` for member completion and `(`
    // for parameter help.
    let triggers = seen.iter().find_map(|reply| match reply {
        LspReply::Triggers {
            language,
            completion,
            signature,
            ..
        } if language == "rust" => Some((completion.clone(), signature.clone())),
        _ => None,
    });
    let (completion, signature) = triggers.expect("no trigger characters from rust-analyzer");
    assert!(completion.contains(&'.'), "{completion:?}");
    assert!(signature.contains(&'('), "{signature:?}");
}
