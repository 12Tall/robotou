//! App tests with a fake language server (the `testing` module of robotou-lsp): document sync,
//! diagnostics, the Problems pane, hover, go to definition, usages and the jump list, and `lsp`.

use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier};
use ratatui::Terminal;
use robotou_lsp::convert::path_to_uri;
use robotou_lsp::testing::{fake_manager, FakeOpts};
use robotou_lsp::LspConfig;
use serde_json::{json, Value};

use crate::modes::Mode;

use crate::app::App;
use crate::ui;

const TIMEOUT: Duration = Duration::from_secs(10);

/// An app over a fake server, with a small project in a temp dir that is removed on drop.
struct Session {
    app: App,
    log: Receiver<Value>,
    dir: PathBuf,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The directory of a session named `name`.
fn session_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("robotou-app-lsp-{}-{name}", std::process::id()))
}

fn session(name: &str, opts: FakeOpts, files: &[(&str, &str)]) -> Session {
    let dir = session_dir(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    for (rel, text) in files {
        fs::write(dir.join(rel), text).unwrap();
    }
    let fake = fake_manager(LspConfig::defaults(), dir.clone(), opts);
    let app = App::new_with_root(&dir).with_lsp(fake.manager);
    Session {
        app,
        log: fake.log,
        dir,
    }
}

impl Session {
    fn file(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn open(&mut self, rel: &str) {
        let path = self.file(rel).to_string_lossy().into_owned();
        self.app.execute("editor.open", vec![path]).unwrap();
    }

    /// Ticks the app until a message with `method` arrives from the client.
    fn wait_for(&mut self, method: &str) -> Value {
        let start = Instant::now();
        loop {
            self.app.tick();
            while let Ok(message) = self.log.try_recv() {
                if message.get("method").and_then(Value::as_str) == Some(method) {
                    return message;
                }
            }
            assert!(start.elapsed() < TIMEOUT, "no {method} was sent");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ticks the app until `done` holds.
    fn wait_until(&mut self, what: &str, done: impl Fn(&App) -> bool) {
        let start = Instant::now();
        while !done(&self.app) {
            self.app.tick();
            assert!(start.elapsed() < TIMEOUT, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn press(&mut self, code: KeyCode, mods: KeyModifiers) {
        self.app.handle_key(KeyEvent::new(code, mods));
    }

    fn screen(&mut self) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(200, 40)).expect("backend");
        terminal
            .draw(|frame| ui::render(frame, &mut self.app))
            .expect("draw");
        terminal.backend().buffer().clone()
    }

    fn screen_text(&mut self) -> String {
        let screen = self.screen();
        rows(&screen).join("\n")
    }
}

#[test]
fn pending_remote_restore_does_not_offer_or_change_local_language_servers() {
    let mut app = App::new_default();
    app.session_reopen = Some(robotou_core::session::RemoteReopen {
        target: "dev".into(),
        root: "/home/dev/work".into(),
        terminals: Vec::new(),
    });
    app.route_lsp(robotou_core::LspReply::InstallQuestion {
        language: "python".into(),
        server: "pyright-langserver".into(),
    });
    assert_eq!(app.lsp_install_questions.len(), 1);
    assert!(matches!(app.mode, Mode::Normal));
    for command in ["install", "uninstall", "scan", "recommend"] {
        let err = app
            .lsp_command(&[command.into(), "python".into()])
            .unwrap_err();
        assert!(err.to_string().contains("pending remote workspace"));
    }
    assert!(app.lsp.take_jobs().is_empty());
}

#[test]
fn missing_server_questions_wait_in_order_until_each_is_answered() {
    let mut app = App::new_default();
    app.route_lsp(robotou_core::LspReply::InstallQuestion {
        language: "python".into(),
        server: "pyright-langserver".into(),
    });
    app.route_lsp(robotou_core::LspReply::InstallQuestion {
        language: "json".into(),
        server: "vscode-json-language-server".into(),
    });

    let Mode::Context(first) = &app.mode else {
        panic!("the first question was not shown");
    };
    assert_eq!(
        first.question.as_deref(),
        Some("this computer: install pyright-langserver for all your projects?")
    );
    assert_eq!(app.lsp_install_questions.len(), 1);

    let answer = first.items[0]
        .command
        .0
        .split_whitespace()
        .skip(1)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    app.answer_lsp_install(&answer).unwrap();
    let Mode::Context(second) = &app.mode else {
        panic!("the second question was lost");
    };
    assert_eq!(
        second.question.as_deref(),
        Some("this computer: install vscode-json-language-server for all your projects?")
    );
    assert!(app.lsp_install_questions.is_empty());
    app.route_lsp(robotou_core::LspReply::InstallQuestion {
        language: "rust".into(),
        server: "rust-analyzer".into(),
    });
    app.workspace_changed();
    assert!(app.lsp_install_questions.is_empty());
    assert!(app.answer_lsp_install(&answer).is_err());
}

/// Exercise discovery through publication without using the developer's PATH,
/// fetching dependencies or changing process-wide variables in parallel tests.
#[cfg(unix)]
#[test]
fn project_auto_local_installs_from_a_marker_once_in_an_isolated_home() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "ROBOTOU_TEST_PROJECT_AUTO_INSTALL";
    let Some(home) = std::env::var_os(CHILD).map(PathBuf::from) else {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let go = bin.join("go");
        fs::write(
            &go,
            r#"#!/bin/sh
[ "$1" = install ] || exit 2
printf '%s\n' "$2" >> "$ROBOTOU_HOME/calls"
printf '#!/bin/sh\nexit 0\n' > "$GOBIN/gopls"
/bin/chmod +x "$GOBIN/gopls"
"#,
        )
        .unwrap();
        fs::set_permissions(&go, fs::Permissions::from_mode(0o755)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lsp_tests::project_auto_local_installs_from_a_marker_once_in_an_isolated_home",
                "--nocapture",
            ])
            .env(CHILD, home.path())
            .env("PATH", bin)
            .env("HOME", home.path())
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(result.success());
        assert!(home.path().join("calls").exists());
        return;
    };
    let project = home.join("workspace");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("go.mod"), "module example").unwrap();
    let config = LspConfig::defaults();
    let mut app = App::new_with_root(&project);
    app.lsp = robotou_lsp::LspManager::new(config, project);
    let spec = robotou_lsp::install::spec("go").unwrap();
    let launcher = robotou_lsp::install::installed_executable(
        &robotou_lsp::install::host_root().unwrap(),
        spec,
    );
    app.set_lsp_project_directory(home.join("choices"));
    let start = Instant::now();
    while !matches!(app.mode, Mode::Confirm(_)) {
        app.poll_lsp();
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!launcher.exists());
    app.answer_confirm(true);
    while !launcher.is_file() {
        app.poll_lsp();
        assert!(start.elapsed() < TIMEOUT, "{}", app.lsp_status_text());
        thread::sleep(Duration::from_millis(10));
    }
    assert!(app
        .lsp_status_text()
        .contains("Automatic downloads allowed"));
    assert_eq!(
        fs::read_to_string(home.join("calls")).unwrap(),
        format!("golang.org/x/tools/gopls@{}\n", spec.version)
    );
    assert!(matches!(app.mode, Mode::Normal));
}

/// The text of each screen row, trailing blanks removed.
fn rows(screen: &Buffer) -> Vec<String> {
    let area = screen.area;
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| screen[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// Cell of the first occurrence of `needle` on the screen: column and row.
fn find(screen: &Buffer, needle: &str) -> Option<(u16, u16)> {
    rows(screen).iter().enumerate().find_map(|(y, row)| {
        row.find(needle).map(|byte| {
            let x = row[..byte].chars().count();
            (x as u16, y as u16)
        })
    })
}

fn position(line: u32, character: u32) -> Value {
    json!({"line": line, "character": character})
}

fn range(start: (u32, u32), end: (u32, u32)) -> Value {
    json!({"start": position(start.0, start.1), "end": position(end.0, end.1)})
}

fn uri_of(dir: &std::path::Path, rel: &str) -> String {
    path_to_uri(&dir.join(rel)).expect("uri")
}

#[test]
fn opening_a_rust_file_sends_did_open_with_its_text() {
    let mut s = session(
        "did-open",
        FakeOpts::default(),
        &[("src/main.rs", "fn main() {}\n")],
    );
    s.open("src/main.rs");
    let message = s.wait_for("textDocument/didOpen");
    assert_eq!(message["params"]["textDocument"]["text"], "fn main() {}\n");
    assert_eq!(message["params"]["textDocument"]["languageId"], "rust");
}

#[test]
fn typing_sends_an_incremental_change_with_the_range_before_the_edit() {
    let opts = FakeOpts {
        incremental: true,
        ..FakeOpts::default()
    };
    let mut s = session("did-change", opts, &[("src/main.rs", "fn main() {}\n")]);
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Char('x'), KeyModifiers::NONE);
    let change = s.wait_for("textDocument/didChange");
    let edit = &change["params"]["contentChanges"][0];
    assert_eq!(edit["range"], range((0, 0), (0, 0)));
    assert_eq!(edit["text"], "x");
    assert!(change["params"]["textDocument"]["version"].as_u64() > Some(0));
}

#[test]
fn saving_sends_did_save_and_closing_sends_did_close() {
    let mut s = session(
        "save-close",
        FakeOpts::default(),
        &[("src/main.rs", "fn main() {}\n")],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Char('s'), KeyModifiers::CONTROL);
    s.wait_for("textDocument/didSave");
    s.app.execute("subtab.close", Vec::new()).unwrap();
    s.wait_for("textDocument/didClose");
}

#[test]
fn diagnostics_are_underlined_in_the_editor_and_listed_in_problems() {
    let opts = FakeOpts {
        diagnostic: Some((0, 3, 0, 7)),
        ..FakeOpts::default()
    };
    let mut s = session("diagnostics", opts, &[("src/main.rs", "fn main() {}\n")]);
    s.app.execute("problems.open", Vec::new()).unwrap();
    s.open("src/main.rs");
    s.wait_until("the diagnostic", |app| !app.problems.is_empty());

    let screen = s.screen();
    let (x, y) = find(&screen, "main()").expect("the line is drawn");
    let cell = &screen[(x, y)];
    assert!(cell.modifier.contains(Modifier::UNDERLINED), "underlined");
    assert_eq!(cell.underline_color, Color::Red, "errors are red");
    assert!(
        !screen[(x - 1, y)].modifier.contains(Modifier::UNDERLINED),
        "only the range is underlined"
    );
    let text = rows(&screen).join("\n");
    assert!(text.contains("Problems (1 error, 0 warnings)"), "{text}");
    assert!(text.contains("src/main.rs"), "{text}");
    assert!(text.contains("1:4 error mismatched types [fake]"), "{text}");
}

#[test]
fn gutter_dot_marks_the_line_with_a_problem() {
    let opts = FakeOpts {
        diagnostic: Some((0, 3, 0, 7)),
        ..FakeOpts::default()
    };
    let mut s = session("gutter", opts, &[("src/main.rs", "fn main() {}\n")]);
    s.open("src/main.rs");
    s.wait_until("the diagnostic", |app| !app.problems.is_empty());
    let screen = s.screen();
    let (x, y) = find(&screen, "fn main").expect("line drawn");
    let dot = &screen[(x - 3, y)];
    assert_eq!(dot.symbol(), "●");
    assert_eq!(dot.fg, Color::Red);
}

#[test]
fn f8_moves_to_the_next_problem_and_the_status_shows_it() {
    let opts = FakeOpts {
        diagnostic: Some((2, 0, 2, 1)),
        ..FakeOpts::default()
    };
    let mut s = session("f2", opts, &[("src/main.rs", "a\nb\nc\n")]);
    s.open("src/main.rs");
    s.wait_until("the diagnostic", |app| !app.problems.is_empty());
    s.press(KeyCode::F(8), KeyModifiers::NONE);
    let text = s.screen_text();
    assert!(
        text.contains("Ln 3, Col 1 · error: mismatched types"),
        "{text}"
    );
    s.press(KeyCode::F(8), KeyModifiers::NONE);
    assert!(
        s.screen_text().contains("Ln 3, Col 1"),
        "a single problem wraps to itself"
    );
}

#[test]
fn ctrl_b_jumps_to_the_definition_and_ctrl_alt_left_comes_back() {
    let dir = session_dir("definition");
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/definition".into(),
        json!([{ "uri": uri_of(&dir, "src/lib.rs"), "range": range((1, 0), (1, 1)) }]),
    );
    let mut s = session(
        "definition",
        opts,
        &[
            ("src/main.rs", "fn main() {}\n"),
            ("src/lib.rs", "pub fn\nf() {}\n"),
        ],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Char('b'), KeyModifiers::CONTROL);
    s.wait_until("the jump", |app| !app.jumps_back.is_empty());
    s.wait_until("the view of lib.rs", |app| {
        app.jumps_back.len() == 1 && app.jumps_forward.is_empty()
    });
    let text = s.screen_text();
    assert!(text.contains("lib.rs"), "{text}");
    assert!(text.contains("Ln 2, Col 1"), "{text}");
    s.press(KeyCode::Left, KeyModifiers::CONTROL | KeyModifiers::ALT);
    let back = s.screen_text();
    assert!(back.contains("main.rs"), "{back}");
    assert!(back.contains("Ln 1, Col 1"), "{back}");
    s.press(KeyCode::Right, KeyModifiers::CONTROL | KeyModifiers::ALT);
    assert!(s.screen_text().contains("Ln 2, Col 1"), "forward again");
}

#[test]
fn find_usages_lists_two_locations_and_enter_jumps_to_the_first() {
    let dir = session_dir("usages");
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/references".into(),
        json!([
            { "uri": uri_of(&dir, "src/main.rs"), "range": range((0, 3), (0, 4)) },
            { "uri": uri_of(&dir, "src/main.rs"), "range": range((1, 0), (1, 1)) }
        ]),
    );
    let mut s = session("usages", opts, &[("src/main.rs", "fn f() {}\nf();\n")]);
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::F(7), KeyModifiers::ALT);
    s.wait_until("the usages", |app| {
        app.panes.values().any(|pane| pane.title() == "Usages (2)")
    });
    let text = s.screen_text();
    assert!(text.contains("main.rs:1:4 fn f() {}"), "{text}");
    assert!(text.contains("main.rs:2:1 f();"), "{text}");
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    let after = s.screen_text();
    assert!(after.contains("Ln 1, Col 4"), "{after}");
    assert!(after.contains("main.rs"), "{after}");
}

#[test]
fn ctrl_q_in_the_editor_shows_hover_and_ctrl_shift_q_quits() {
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/hover".into(),
        json!({"contents": {"kind": "plaintext", "value": "Adds two numbers."}}),
    );
    let mut s = session("hover", opts, &[("src/main.rs", "fn main() {}\n")]);
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Char('q'), KeyModifiers::CONTROL);
    s.wait_until("the hover", |app| {
        app.panes.values().any(|pane| pane.wants_esc())
    });
    let text = s.screen_text();
    assert!(text.contains("Adds two numbers."), "{text}");
    assert!(!s.app.quit, "Ctrl+Q is hover in the editor, not quit");
    s.press(KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        !s.screen_text().contains("Adds two numbers."),
        "Esc closes it"
    );
    s.press(KeyCode::Char('q'), KeyModifiers::ALT);
    assert!(crate::confirm::asked(&s.app).contains("Quit robotou?"));
    s.press(KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(s.app.quit, "Alt+Q quits after confirmation");
}

#[test]
fn lsp_command_lists_the_running_server() {
    let mut s = session(
        "lsp-status",
        FakeOpts::default(),
        &[("src/main.rs", "fn main() {}\n")],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.app.execute("lsp.status", Vec::new()).unwrap();
    let listing = s.app.lsp.status();
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].language, "rust");
    let text = s.screen_text();
    assert!(
        text.contains("lsp [RO]"),
        "a read-only tab named lsp: {text}"
    );
    assert!(text.contains("rust  "), "{text}");
    assert!(text.contains("running"), "{text}");
}

#[test]
fn problems_pane_updates_live_when_diagnostics_arrive() {
    let opts = FakeOpts {
        diagnostic: Some((0, 3, 0, 7)),
        ..FakeOpts::default()
    };
    let mut s = session("problems-live", opts, &[("src/main.rs", "fn main() {}\n")]);
    s.app.execute("problems.open", Vec::new()).unwrap();
    assert!(s.screen_text().contains("Problems (0 errors, 0 warnings)"));
    s.open("src/main.rs");
    s.wait_until("the problem", |app| {
        app.panes
            .values()
            .any(|pane| pane.title() == "Problems (1 error, 0 warnings)")
    });
    s.app.execute("problems.open", Vec::new()).unwrap();
    let panes = s
        .app
        .panes
        .values()
        .filter(|pane| pane.kind() == robotou_core::PaneKind::Problems)
        .count();
    assert_eq!(
        panes, 1,
        "problems focuses the open pane instead of adding one"
    );
}

#[test]
fn lsp_restart_starts_a_new_server_and_resends_the_document() {
    let mut s = session(
        "lsp-restart",
        FakeOpts::default(),
        &[("src/main.rs", "fn main() {}\n")],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.app.execute("lsp.status", vec!["restart".into()]).unwrap();
    assert_eq!(
        s.app.status.as_ref().map(|(m, _)| m.as_str()),
        Some("restarting the rust server")
    );
    let reopened = s.wait_for("textDocument/didOpen");
    assert_eq!(reopened["params"]["textDocument"]["text"], "fn main() {}\n");
    assert_eq!(s.app.lsp.status().len(), 1);
}

#[test]
fn hover_in_a_file_without_a_server_says_so() {
    let mut s = session(
        "no-server",
        FakeOpts::default(),
        &[("README.txt", "# hi\n")],
    );
    s.open("README.txt");
    s.press(KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert_eq!(
        s.app.status.as_ref().map(|(m, _)| m.as_str()),
        Some("no language server for this file")
    );
}

#[test]
fn go_to_definition_with_no_answer_says_so() {
    let mut opts = FakeOpts::default();
    opts.canned
        .insert("textDocument/definition".into(), Value::Null);
    let mut s = session("no-definition", opts, &[("src/main.rs", "fn main() {}\n")]);
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Char('b'), KeyModifiers::CONTROL);
    s.wait_until("the answer", |app| {
        app.status
            .as_ref()
            .is_some_and(|(m, _)| m == "no definition found")
    });
    assert!(s.app.jumps_back.is_empty(), "nothing was jumped from");
}

/// Ticks the app until the screen shows `needle`.
fn wait_text(s: &mut Session, needle: &str) {
    let start = Instant::now();
    loop {
        s.app.tick();
        if s.screen_text().contains(needle) {
            return;
        }
        assert!(
            start.elapsed() < TIMEOUT,
            "timed out waiting for {needle:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// Lets the app run for a moment so that answers already on their way are handled.
fn settle(s: &mut Session) {
    for _ in 0..20 {
        s.app.tick();
        thread::sleep(Duration::from_millis(5));
    }
}

/// The text the screen shows on the row with `needle`, for assertions on one line.
fn row_with(s: &mut Session, needle: &str) -> Option<String> {
    rows(&s.screen())
        .into_iter()
        .find(|row| row.contains(needle))
}

fn completion_reply(make_value_import: bool) -> Value {
    let mut item = json!({
        "label": "make_value",
        "kind": 3,
        "detail": "fn() -> u8",
        "textEdit": {
            "range": range((1, 8), (1, 10)),
            "newText": "make_value",
        },
    });
    if make_value_import {
        item["additionalTextEdits"] = json!([{
            "range": range((0, 0), (0, 0)),
            "newText": "use x::make_value;\n",
        }]);
    }
    json!([item, {
        "label": "zeta",
        "kind": 6,
        "detail": "",
        "textEdit": {"range": range((1, 8), (1, 10)), "newText": "zeta"},
    }])
}

#[test]
fn ctrl_space_completion_inserts_the_text_edit_and_its_import_as_one_undo_step() {
    let mut opts = FakeOpts::default();
    opts.canned
        .insert("textDocument/completion".into(), completion_reply(true));
    let mut s = session(
        "completion-accept",
        opts,
        &[("src/main.rs", "fn main() {}\nlet v = ma\n")],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Down, KeyModifiers::NONE);
    s.press(KeyCode::End, KeyModifiers::NONE);
    s.press(KeyCode::Char(' '), KeyModifiers::CONTROL);
    wait_text(&mut s, "make_value");
    let text = s.screen_text();
    assert!(text.contains("function"), "kind is shown: {text}");
    assert!(
        !text.contains("zeta"),
        "a candidate that does not match is filtered out: {text}"
    );
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    let text = s.screen_text();
    assert!(text.contains("let v = make_value"), "{text}");
    assert!(text.contains("use x::make_value;"), "{text}");
    assert!(!text.contains("let v = ma\n"), "{text}");
    s.press(KeyCode::Char('z'), KeyModifiers::CONTROL);
    let text = s.screen_text();
    assert!(
        text.contains("let v = ma"),
        "one undo restores the text: {text}"
    );
    assert!(!text.contains("use x::"), "and the import: {text}");
}

#[test]
fn completion_filters_as_you_type_and_esc_closes_it() {
    let mut opts = FakeOpts::default();
    opts.canned
        .insert("textDocument/completion".into(), completion_reply(false));
    let mut s = session(
        "completion-filter",
        opts,
        &[("src/main.rs", "fn main() {}\nlet v = ma\n")],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Down, KeyModifiers::NONE);
    s.press(KeyCode::End, KeyModifiers::NONE);
    s.press(KeyCode::Char(' '), KeyModifiers::CONTROL);
    wait_text(&mut s, "make_value");

    s.press(KeyCode::Char('k'), KeyModifiers::NONE);
    settle(&mut s);
    assert!(
        s.screen_text().contains("make_value"),
        "typing keeps it open"
    );
    assert!(s.screen_text().contains("let v = mak"));

    s.press(KeyCode::Esc, KeyModifiers::NONE);
    settle(&mut s);
    assert!(
        !s.screen_text().contains("make_value"),
        "Esc closes the list"
    );
    assert!(
        s.screen_text().contains("let v = mak"),
        "Esc inserts nothing"
    );
}

#[test]
fn embedded_jx_without_daemon_completes_in_local_and_old_ssh_workspaces() {
    for remote in [false, true] {
        let mut s = session(
            if remote {
                "jx-ssh-no-daemon"
            } else {
                "jx-local-no-daemon"
            },
            FakeOpts::default(),
            &[("src/main.jx", " // ready\n")],
        );
        s.app.lsp = robotou_lsp::LspManager::with_spawner(
            LspConfig::defaults(),
            s.dir.clone(),
            crate::remote::local_lsp_spawner(None),
        );
        if remote {
            s.app
                .lsp
                .set_remote(s.dir.clone(), Box::new(|_, _, _, _| panic!("old host")));
        }
        s.open("src/main.jx");
        s.app.handle_paste("JSON.");
        wait_text(&mut s, "stringify");
        assert_eq!(s.app.lsp.local_buffer_only("jx"), remote);
        s.press(KeyCode::Esc, KeyModifiers::NONE);
        s.app
            .run_status_item(crate::statusbar::StatusItem::Language, (90, 38));
        s.press(KeyCode::Enter, KeyModifiers::NONE);
        wait_text(&mut s, "stringify");
    }
}

#[test]
fn jx_committed_text_triggers_completion_and_the_manager_finds_jx_lsp() {
    let mut s = session(
        "jx-commit",
        FakeOpts::default(),
        &[("src/main.jx", " // ready\n")],
    );
    s.open("src/main.jx");
    s.wait_for("textDocument/didOpen");
    assert_eq!(s.app.language_text().as_deref(), Some("JX LSP ✓"));
    s.app.handle_paste("JSON.");
    let request = s.wait_for("textDocument/completion");
    assert_eq!(request["params"]["position"]["character"], 5);
    assert_eq!(request["params"]["context"]["triggerCharacter"], ".");
    s.app.execute("lsp.manage", vec![]).unwrap();
    assert!(matches!(&s.app.mode, Mode::Lsp(m) if m.rows()[m.selected].contains("jx-lsp")));
    filter_package(&mut s, "JX LSP");
    assert!(
        matches!(&s.app.mode, Mode::Lsp(m) if m.rows().len() == 1 && m.rows()[0].contains("built in"))
    );
}

#[test]
fn typing_a_dot_asks_the_server_with_the_trigger_character() {
    let mut s = session(
        "completion-dot",
        FakeOpts::default(),
        &[("src/main.rs", "fn main() {}\n")],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::End, KeyModifiers::NONE);
    s.press(KeyCode::Char('.'), KeyModifiers::NONE);
    let request = s.wait_for("textDocument/completion");
    assert_eq!(request["params"]["context"]["triggerCharacter"], ".");
    assert_eq!(request["params"]["context"]["triggerKind"], 2);
}

#[test]
fn signature_help_opens_after_a_paren_and_closes_after_the_matching_close() {
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/signatureHelp".into(),
        json!({
            "signatures": [{
                "label": "fn add(a: i32, b: i32) -> i32",
                "parameters": [{"label": "a: i32"}, {"label": "b: i32"}],
            }],
            "activeSignature": 0,
            "activeParameter": 1,
        }),
    );
    let mut s = session("signature", opts, &[("src/main.rs", "let v = add\n")]);
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::End, KeyModifiers::NONE);
    s.press(KeyCode::Char('('), KeyModifiers::NONE);
    s.wait_for("textDocument/signatureHelp");
    wait_text(&mut s, "fn add(a: i32, b: i32) -> i32");

    // The active parameter is bold.
    let screen = s.screen();
    let (x, y) = find(&screen, "b: i32").expect("parameter drawn");
    assert!(screen[(x, y)].modifier.contains(Modifier::BOLD));
    let (ax, ay) = find(&screen, "a: i32").expect("first parameter drawn");
    assert!(
        !screen[(ax, ay)].modifier.contains(Modifier::BOLD),
        "only the active one"
    );

    // The popup does not take ordinary keys.
    s.press(KeyCode::Char('1'), KeyModifiers::NONE);
    assert!(s.screen_text().contains("let v = add(1"));
    assert!(s.screen_text().contains("fn add(a: i32"), "still open");

    s.press(KeyCode::Char(')'), KeyModifiers::NONE);
    assert!(
        !s.screen_text().contains("fn add(a: i32"),
        "the matching `)` closes it"
    );
}

#[test]
fn shift_f6_renames_in_two_files_opening_the_second_and_one_undo_per_file() {
    let dir = session_dir("rename-two");
    let main_uri = path_to_uri(&dir.join("src/main.rs")).expect("uri");
    let other_uri = path_to_uri(&dir.join("src/other.rs")).expect("uri");
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/rename".into(),
        json!({"changes": {
            main_uri: [{"range": range((0, 3), (0, 7)), "newText": "entry"}],
            other_uri: [{"range": range((0, 12), (0, 16)), "newText": "entry"}],
        }}),
    );
    let mut s = session(
        "rename-two",
        opts,
        &[
            ("src/main.rs", "fn main() {}\n"),
            ("src/other.rs", "fn call() { main(); }\n"),
        ],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    for _ in 0..3 {
        s.press(KeyCode::Right, KeyModifiers::NONE);
    }
    s.press(KeyCode::F(2), KeyModifiers::NONE);
    assert!(s.screen_text().contains("Rename to: main"), "prefilled");
    for _ in 0..4 {
        s.press(KeyCode::Backspace, KeyModifiers::NONE);
    }
    for c in "entry".chars() {
        s.press(KeyCode::Char(c), KeyModifiers::NONE);
    }
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    s.wait_for("textDocument/rename");
    wait_text(&mut s, "renamed in 2 files");

    let text = s.screen_text();
    assert!(
        text.contains("fn call() { entry(); }"),
        "second file opened: {text}"
    );
    assert!(
        row_with(&mut s, "other.rs ●").is_some(),
        "the file is dirty: {text}"
    );
    assert_eq!(
        fs::read_to_string(dir.join("src/main.rs")).unwrap(),
        "fn main() {}\n",
        "nothing is saved"
    );

    s.press(KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(
        s.screen_text().contains("fn call() { main(); }"),
        "one undo"
    );
    s.press(KeyCode::Left, KeyModifiers::ALT);
    let text = s.screen_text();
    assert!(text.contains("fn entry() {}"), "first file renamed: {text}");
    assert!(row_with(&mut s, "main.rs ●").is_some(), "and dirty");
    s.press(KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(
        s.screen_text().contains("fn main() {}"),
        "one undo for that file too"
    );
}

#[test]
fn ctrl_alt_l_formats_as_one_undo_step_and_keeps_the_line() {
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/formatting".into(),
        json!([{"range": range((0, 0), (0, 12)), "newText": "fn main() {}\n"}]),
    );
    let mut s = session("format", opts, &[("src/main.rs", "fn main(){}\n")]);
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    for _ in 0..3 {
        s.press(KeyCode::Right, KeyModifiers::NONE);
    }
    s.press(
        KeyCode::Char('l'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    );
    s.wait_for("textDocument/formatting");
    wait_text(&mut s, "formatted");
    let text = s.screen_text();
    assert!(text.contains("fn main() {}"), "{text}");
    assert!(
        text.contains("Ln 1, Col 4"),
        "the cursor stays on its line: {text}"
    );
    s.press(KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(s.screen_text().contains("fn main(){}"), "one undo");
}

#[test]
fn alt_enter_lists_actions_and_runs_the_edit_or_the_command() {
    let dir = session_dir("code-actions");
    let uri = path_to_uri(&dir.join("src/main.rs")).expect("uri");
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/codeAction".into(),
        json!([
            {
                "title": "Add import",
                "kind": "quickfix",
                "edit": {"changes": {uri: [{
                    "range": range((0, 0), (0, 0)),
                    "newText": "use std::fmt;\n",
                }]}},
            },
            {"title": "Run fixer", "command": "fixer.run", "arguments": [1]},
        ]),
    );
    let mut s = session("code-actions", opts, &[("src/main.rs", "fn main() {}\n")]);
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    s.press(KeyCode::Enter, KeyModifiers::ALT);
    wait_text(&mut s, "Run fixer");
    assert!(s.screen_text().contains("Add import"));
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        s.screen_text().contains("use std::fmt;"),
        "the edit of the first action is applied"
    );

    s.press(KeyCode::Enter, KeyModifiers::ALT);
    wait_text(&mut s, "Run fixer");
    s.press(KeyCode::Down, KeyModifiers::NONE);
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    let command = s.wait_for("workspace/executeCommand");
    assert_eq!(command["params"]["command"], "fixer.run");
    assert_eq!(command["params"]["arguments"], json!([1]));
}

#[test]
fn at_in_the_palette_lists_the_file_s_symbols_and_enter_goes_there() {
    let mut opts = FakeOpts::default();
    opts.canned.insert(
        "textDocument/documentSymbol".into(),
        json!([
            {"name": "main", "kind": 12, "range": range((0, 0), (0, 12)),
             "selectionRange": range((0, 3), (0, 7))},
            {"name": "helper", "kind": 12, "range": range((2, 0), (2, 14)),
             "selectionRange": range((2, 3), (2, 9))},
        ]),
    );
    let mut s = session(
        "symbols",
        opts,
        &[("src/main.rs", "fn main() {}\n\nfn helper() {}\n")],
    );
    s.open("src/main.rs");
    s.wait_for("textDocument/didOpen");
    // Alt+Shift+N opens the palette on `@`.
    s.press(KeyCode::Char('N'), KeyModifiers::ALT | KeyModifiers::SHIFT);
    s.wait_for("textDocument/documentSymbol");
    s.wait_until("the symbols", |app| match &app.mode {
        crate::modes::Mode::Palette(st) => st.rows.len() == 2,
        _ => false,
    });
    let text = s.screen_text();
    assert!(text.contains("Go to symbol"), "{text}");
    assert!(text.contains("helper"), "{text}");
    for c in "help".chars() {
        s.press(KeyCode::Char(c), KeyModifiers::NONE);
    }
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    s.wait_until("the jump", |app| !app.jumps_back.is_empty());
    let text = s.screen_text();
    assert!(text.contains("Ln 3, Col 4"), "{text}");
}

#[test]
fn at_without_a_language_server_says_so() {
    let mut s = session("symbols-none", FakeOpts::default(), &[("notes.txt", "x\n")]);
    s.open("notes.txt");
    s.app.execute("palette.open", vec!["@".into()]).unwrap();
    let text = s.screen_text();
    assert!(text.contains("no language server for this file"), "{text}");
}

fn package_session(name: &str) -> (Session, Receiver<String>) {
    use std::sync::Arc;
    let mut s = session(name, FakeOpts::default(), &[]);
    let (events, rx) = std::sync::mpsc::channel();
    let installs = events.clone();
    s.app.lsp.set_remote_with_installer(
        s.dir.clone(),
        Box::new(|_, _, _, _| panic!("unexpected server launch")),
        Some(robotou_lsp::RemoteInstaller {
            platform: robotou_lsp::install::Platform::new("linux", "x86_64"),
            resolve: Arc::new(|language, _, private| {
                Ok(match language {
                    "rust" => Some("/usr/bin/rust-analyzer".into()),
                    "html" | "css" | "json" if private => Some("/managed/server".into()),
                    _ => None,
                })
            }),
            install: Arc::new(move |language, cancelled| {
                installs.send(format!("install {language}")).unwrap();
                let start = Instant::now();
                while !cancelled.load(std::sync::atomic::Ordering::Relaxed)
                    && start.elapsed() < TIMEOUT
                {
                    thread::sleep(Duration::from_millis(2));
                }
                let _ = installs.send("cancelled".into());
                Err("cancelled".into())
            }),
            uninstall: Arc::new(move |language| {
                events.send(format!("remove {language}")).unwrap();
                Ok(())
            }),
        }),
    );
    s.app.execute("lsp.manage", vec![]).unwrap();
    s.wait_until("package check", |app| !app.lsp.checking_packages());
    s.screen();
    (s, rx)
}

fn filter_package(s: &mut Session, query: &str) {
    s.press(KeyCode::Char('f'), KeyModifiers::CONTROL);
    s.app.handle_paste(query);
    s.press(KeyCode::Enter, KeyModifiers::NONE);
}

#[test]
fn lsp_manager_filters_and_cancels_one_shared_installation() {
    let (mut s, rx) = package_session("package-install");
    filter_package(&mut s, "javascript");
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    let Mode::Confirm(state) = &s.app.mode else {
        panic!("missing install review")
    };
    assert!(state.confirm.items.iter().any(|lang| lang == "typescript"));
    assert!(!s.app.mode.keys().iter().any(|(key, _)| *key == "y"));
    s.press(KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(matches!(s.app.mode, Mode::Confirm(_)));
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    assert!(rx.try_recv().is_err());
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    s.press(KeyCode::Tab, KeyModifiers::NONE);
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), "install javascript");
    assert!(s.screen_text().contains("installing"));
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(s.app.mode, Mode::Lsp(_)));
    s.press(KeyCode::Esc, KeyModifiers::NONE);
    filter_package(&mut s, "typescript");
    assert!(s.app.lsp.package_installing("typescript"));
    assert!(s.app.lsp.uninstall("typescript").is_err());
    s.press(KeyCode::Char('x'), KeyModifiers::NONE);
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), "cancelled");
    s.wait_until("cancel", |app| !app.lsp.package_installing("javascript"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn lsp_manager_verifies_shared_removal_and_rejects_path() {
    let (mut s, rx) = package_session("package-remove");
    filter_package(&mut s, "rust");
    assert!(s.screen_text().contains("PATH"));
    s.press(KeyCode::Delete, KeyModifiers::NONE);
    assert!(matches!(s.app.mode, Mode::Lsp(_)));
    s.press(KeyCode::Esc, KeyModifiers::NONE);
    filter_package(&mut s, "html");
    s.press(KeyCode::Delete, KeyModifiers::NONE);
    let Mode::Confirm(state) = &s.app.mode else {
        panic!("missing removal review")
    };
    for lang in ["html", "json", "css"] {
        assert!(state.confirm.items.iter().any(|item| item == lang));
    }
    s.press(KeyCode::Esc, KeyModifiers::NONE);
    assert!(rx.try_recv().is_err());
    s.press(KeyCode::Delete, KeyModifiers::NONE);
    s.app.answer_confirm(true);
    assert!(s.app.lsp.package_removing("css"));
    s.app.lsp.install("css");
    assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), "remove html");
    s.wait_until("remove", |app| !app.lsp.package_removing("html"));
    assert!(s.screen_text().contains("not checked on host"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn lsp_manager_rejects_a_confirmation_after_reconnection() {
    let (mut s, rx) = package_session("package-switch");
    filter_package(&mut s, "html");
    s.press(KeyCode::Delete, KeyModifiers::NONE);
    assert!(matches!(s.app.mode, Mode::Confirm(_)));
    s.app.lsp.clear_remote();
    s.app.answer_confirm(true);
    assert!(matches!(s.app.mode, Mode::Normal));
    assert!(rx.try_recv().is_err());
}

#[test]
fn lsp_manager_narrow_mouse_keyboard_and_empty_filter() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut s = session("package-mouse", FakeOpts::default(), &[]);
    s.app.execute("lsp.status", vec!["manage".into()]).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(38, 10)).unwrap();
    terminal
        .draw(|frame| ui::render(frame, &mut s.app))
        .unwrap();
    let area = ui::popup_area(s.app.screen);
    let click = |kind| MouseEvent {
        kind,
        column: area.x + 2,
        row: area.y + 3,
        modifiers: KeyModifiers::NONE,
    };
    s.app
        .handle_mouse(click(MouseEventKind::Down(MouseButton::Left)));
    assert!(matches!(&s.app.mode,Mode::Lsp(state) if state.selected==1));
    s.app.handle_mouse(click(MouseEventKind::ScrollDown));
    assert!(matches!(&s.app.mode,Mode::Lsp(state) if state.selected==2));
    s.press(KeyCode::Up, KeyModifiers::NONE);
    assert!(matches!(&s.app.mode,Mode::Lsp(state) if state.selected==1));
    filter_package(&mut s, "no-such-language");
    s.press(KeyCode::Enter, KeyModifiers::NONE);
    assert!(s.screen_text().contains("No matches"));
    s.press(KeyCode::Esc, KeyModifiers::NONE);
    s.press(KeyCode::F(5), KeyModifiers::NONE);
    assert!(matches!(&s.app.mode,Mode::Lsp(state) if state.rows().len()>1));
    s.press(KeyCode::Esc, KeyModifiers::NONE);
    assert!(matches!(s.app.mode, Mode::Normal));
}
