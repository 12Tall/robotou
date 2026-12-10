//! Debugging in the app, against the fake adapter of `robotou_dap::testing`: its "program" is
//! the file given to `debug`, run one line at a time.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use robotou_core::{LspPos, PaneKind};
use serde_json::json;

use crate::app::App;
use crate::ui;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("robotou-debug-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    dir
}

/// An app on a project whose `src/main.rs` has ten lines, open in the editor, with the fake
/// adapter.
fn debug_app(name: &str) -> (App, PathBuf) {
    let root = scratch(name);
    let main = root.join("src").join("main.rs");
    let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
    std::fs::write(&main, text).unwrap();
    let mut app = App::new_with_root(&root);
    app.debug.spawn = |_, _, _| Ok(robotou_dap::testing::fake_adapter_mapped(None).0);
    app.open_file(main.clone());
    wait(&mut app, "the file never opened", |app| {
        app.panes
            .values()
            .any(|p| p.open_file_text(&main).is_some())
    });
    (app, main)
}

fn wait(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> bool) {
    let start = Instant::now();
    while !done(app) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{what}; status: {:?}",
            app.status
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn screen(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(160, 48)).unwrap();
    terminal.draw(|frame| ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn notice(app: &App) -> String {
    app.status
        .as_ref()
        .map(|(s, _)| s.clone())
        .unwrap_or_default()
}

/// Puts the editor's cursor on `line` (one based) of `path` and sets a breakpoint there.
fn breakpoint_at(app: &mut App, path: &Path, line: u32) {
    app.open_place(path, LspPos::new(line - 1, 0));
    app.execute("debug.toggle_breakpoint", Vec::new()).unwrap();
}

/// The session's paused line, once the variables are in.
fn paused_line(app: &App) -> Option<u32> {
    let s = app.debug.session.as_ref()?;
    let locals = s.scopes().first().is_some_and(|sc| !sc.rows.is_empty());
    locals
        .then(|| s.current_location().map(|(_, l)| l))
        .flatten()
}

fn key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    app.handle_key(KeyEvent::new(code, mods));
}

#[test]
fn f9_sets_and_clears_a_breakpoint_shown_in_the_gutter() {
    let (mut app, main) = debug_app("f9");
    app.open_place(&main, LspPos::new(2, 0));
    key(&mut app, KeyCode::F(9), KeyModifiers::NONE);
    assert_eq!(
        app.debug.breakpoints[&main]
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        [3]
    );
    let shown = screen(&mut app);
    // Not running: the debugger has not confirmed it, so the mark is hollow.
    assert!(shown.lines().any(|l| l.contains("○ 3 line 3")), "{shown}");
    key(&mut app, KeyCode::F(9), KeyModifiers::NONE);
    assert!(app.debug.breakpoints.is_empty());
    assert!(!screen(&mut app).contains("○ 3 line 3"));
}

#[test]
fn debug_needs_a_program_that_exists() {
    let (mut app, _) = debug_app("usage");
    app.execute("debug.start", Vec::new()).unwrap();
    assert!(
        notice(&app).starts_with("usage: debug <program>"),
        "{}",
        notice(&app)
    );
    app.execute("debug.start", vec!["target/debug/nothing".into()])
        .unwrap();
    assert!(notice(&app).contains("no program at"), "{}", notice(&app));
    app.execute("debug.step_over", Vec::new()).unwrap();
    assert!(notice(&app).contains("no program is being debugged"));
    assert!(app.debug.session.is_none());
}

#[test]
fn a_debug_run_pauses_at_breakpoints_steps_shows_variables_and_runs_again_with_f5() {
    let (mut app, main) = debug_app("run");
    breakpoint_at(&mut app, &main, 3);
    breakpoint_at(&mut app, &main, 6);
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    assert!(
        app.find_center_pane(&PaneKind::Debug).is_some(),
        "the pane opened"
    );
    wait(&mut app, "never paused at 3", |app| {
        paused_line(app) == Some(3)
    });
    app.tick();
    let shown = screen(&mut app);
    assert!(
        shown.contains("paused (breakpoint) at main.rs:3"),
        "{shown}"
    );
    assert!(shown.contains("▸ inner src/main.rs:3"), "{shown}");
    assert!(shown.contains("line: u32 = 3"), "{shown}");
    assert!(
        shown.contains("● src/main.rs:6"),
        "verified once running: {shown}"
    );
    // The editor shows the paused line and the confirmed breakpoints.
    assert!(shown.lines().any(|l| l.contains("▶ 3 line 3")), "{shown}");
    assert!(shown.lines().any(|l| l.contains("● 6 line 6")), "{shown}");

    key(&mut app, KeyCode::F(10), KeyModifiers::NONE);
    wait(&mut app, "never stepped to 4", |app| {
        paused_line(app) == Some(4)
    });
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    wait(&mut app, "never paused at 6", |app| {
        paused_line(app) == Some(6)
    });

    // Expand `point` (scope 0, row 1).
    app.execute("debug.toggle_var", vec!["0".into(), "1".into()])
        .unwrap();
    wait(&mut app, "point never expanded", |app| {
        screen(app).contains("x = 1")
    });
    assert!(screen(&mut app).contains("▾ point = Point"));

    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    wait(&mut app, "never ended", |app| {
        app.debug.session.as_ref().is_some_and(|s| s.ended())
    });
    app.tick();
    let shown = screen(&mut app);
    assert!(shown.contains("the program exited with code 0"), "{shown}");
    assert!(shown.contains("ran from 6"), "{shown}");
    // (The debug pane's title row has the toolbar's ▶.)
    assert!(
        !shown
            .lines()
            .any(|l| l.contains("▶ ") && !l.contains("Debug ×")),
        "no paused line any more: {shown}"
    );

    // F5 with no session starts the last program again; the breakpoints are kept.
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    wait(&mut app, "never paused at 3 again", |app| {
        paused_line(app) == Some(3)
    });
    key(&mut app, KeyCode::F(5), KeyModifiers::SHIFT);
    app.tick();
    assert!(screen(&mut app).contains("stopped"));
    assert!(app.debug.session.as_ref().is_some_and(|s| s.ended()));
}

#[test]
fn a_lost_debug_connection_is_shown_blocks_commands_but_still_allows_stop() {
    let (mut app, main) = debug_app("outage");
    let lost = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&lost);
    let (client, received) = robotou_dap::testing::fake_adapter();
    let client = client.with_connection_status(
        Arc::new(move || watch.load(Ordering::SeqCst)),
        Arc::new(|| None),
    );
    let mut wanted = BTreeMap::new();
    wanted.insert(main.clone(), vec![2]);
    let launch = json!({"program": main, "source": main, "lines": 10});
    let mut session = robotou_dap::Session::start(client, launch, wanted);
    let start = Instant::now();
    while session.current_location().map(|(_, line)| line) != Some(2) {
        assert!(start.elapsed() < Duration::from_secs(5), "never paused");
        session.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    app.debug.session = Some(session);
    app.execute("debug.open", Vec::new()).unwrap();

    lost.store(true, Ordering::SeqCst);
    app.tick();
    let shown = screen(&mut app);
    assert!(
        shown.contains("connection lost; debug session is waiting"),
        "{shown}"
    );
    let pane = app.find_center_pane(&PaneKind::Debug).unwrap();
    let tools = app.panes[&pane].toolbar();
    assert!(
        !tools
            .iter()
            .find(|tool| tool.command == "debug.continue")
            .unwrap()
            .enabled
    );
    assert!(
        tools
            .iter()
            .find(|tool| tool.command == "debug.stop")
            .unwrap()
            .enabled
    );

    app.execute("debug.step_over", Vec::new()).unwrap();
    assert_eq!(
        notice(&app),
        "debug connection lost; the session is waiting"
    );
    assert!(!app.debug.session.as_ref().unwrap().ended());
    breakpoint_at(&mut app, &main, 8);
    lost.store(false, Ordering::SeqCst);
    wait(&mut app, "the outage breakpoint was not sent", |_| {
        robotou_dap::testing::commands(&received)
            .iter()
            .filter(|command| *command == "setBreakpoints")
            .count()
            == 2
    });
    assert_eq!(
        app.debug
            .session
            .as_ref()
            .and_then(|session| session.current_location().map(|(_, line)| line)),
        Some(2),
        "the pause survived reconnecting"
    );

    lost.store(true, Ordering::SeqCst);
    app.tick();
    app.execute("debug.stop", Vec::new()).unwrap();
    assert!(app.debug.session.as_ref().unwrap().ended());
}

#[test]
fn a_waiting_debug_session_is_in_the_status_with_the_editor_focused() {
    let (mut app, main) = debug_app("waiting-status");
    let (client, _) = robotou_dap::testing::fake_adapter();
    let lost = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&lost);
    let client = client.with_connection_status(
        Arc::new(move || watch.load(Ordering::SeqCst)),
        Arc::new(|| None),
    );
    let mut wanted = BTreeMap::new();
    wanted.insert(main.clone(), vec![2]);
    let launch = json!({"program": main, "source": main, "lines": 10});
    let mut session = robotou_dap::Session::start(client, launch, wanted);
    let start = Instant::now();
    while session.current_location().map(|(_, line)| line) != Some(2) {
        assert!(start.elapsed() < Duration::from_secs(5), "never paused");
        session.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    app.debug.session = Some(session);
    app.execute("debug.open", Vec::new()).unwrap();
    app.open_place(&main, LspPos::new(1, 0));

    lost.store(true, Ordering::SeqCst);
    app.tick();
    let shown = screen(&mut app);
    let status = shown.lines().rev().nth(1).unwrap_or_default();
    assert!(status.contains("debug waiting"), "{status}");
    app.debug.session.as_mut().unwrap().stop();
}

#[test]
fn quitting_stops_the_debugger_before_the_app_leaves() {
    let (mut app, main) = debug_app("quit");
    breakpoint_at(&mut app, &main, 5);
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    wait(&mut app, "never paused", |app| paused_line(app) == Some(5));
    app.execute("app.quit", Vec::new()).unwrap();
    assert!(app.quit);
    assert!(app.debug.session.as_ref().unwrap().ended());
}

struct EndsWhen(Receiver<()>);

impl Read for EndsWhen {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        self.0.recv().ok();
        Ok(0)
    }
}

impl BufRead for EndsWhen {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.0.recv().ok();
        Ok(&[])
    }

    fn consume(&mut self, _amount: usize) {}
}

struct UnresponsiveDebugProcess {
    killed: Arc<AtomicBool>,
}

impl robotou_lsp::process::Process for UnresponsiveDebugProcess {
    fn ended(&mut self) -> io::Result<bool> {
        Ok(false)
    }

    fn kill(&mut self) {
        self.killed.store(true, Ordering::SeqCst);
    }
}

fn unresponsive_debug_client(
    killed: Arc<AtomicBool>,
) -> (robotou_dap::DapClient, std::sync::mpsc::Sender<()>) {
    let (end, ending) = std::sync::mpsc::channel();
    let client = robotou_dap::DapClient::over(
        robotou_lsp::process::Started {
            stdout: Box::new(EndsWhen(ending)),
            stdin: Box::new(io::sink()),
            stderr: None,
            process: Box::new(UnresponsiveDebugProcess { killed }),
        },
        None,
    );
    (client, end)
}

#[test]
fn quit_shares_its_deadline_between_a_cancelled_start_and_the_running_debugger() {
    let (mut app, _) = debug_app("shared-quit-deadline");
    let (late_start, frozen_start) = std::sync::mpsc::channel();
    app.debug.set_pending_for_test(frozen_start);
    app.cancel_debug_start();

    let local_killed = Arc::new(AtomicBool::new(false));
    let (client, local_output) = unresponsive_debug_client(Arc::clone(&local_killed));
    app.debug.session = Some(robotou_dap::Session::start(
        client,
        json!({}),
        BTreeMap::new(),
    ));

    let started = Instant::now();
    app.execute("app.quit", Vec::new()).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(800),
        "quit did not give the debugger its grace: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1_800),
        "quit used more than one deadline: {elapsed:?}"
    );
    assert!(local_killed.load(Ordering::SeqCst));
    assert!(app.quit);

    let late_killed = Arc::new(AtomicBool::new(false));
    let (late, late_output) = unresponsive_debug_client(Arc::clone(&late_killed));
    late_start.send(Ok(late)).unwrap();
    let since = Instant::now();
    while !late_killed.load(Ordering::SeqCst) {
        assert!(since.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    drop((local_output, late_output));
}

#[test]
fn a_breakpoint_set_while_running_is_sent_and_reached() {
    let (mut app, main) = debug_app("live");
    breakpoint_at(&mut app, &main, 2);
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    wait(&mut app, "never paused at 2", |app| {
        paused_line(app) == Some(2)
    });
    breakpoint_at(&mut app, &main, 8);
    app.execute("debug.continue", Vec::new()).unwrap();
    wait(&mut app, "never paused at 8", |app| {
        paused_line(app) == Some(8)
    });
}

#[test]
fn enter_in_the_debug_pane_picks_frames_and_expands_variables() {
    let (mut app, main) = debug_app("pane");
    breakpoint_at(&mut app, &main, 5);
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    wait(&mut app, "never paused at 5", |app| {
        paused_line(app) == Some(5)
    });
    let pane = app.find_center_pane(&PaneKind::Debug).unwrap();
    app.focus_pane(pane);
    // Rows Enter acts on: frame inner, frame main, `point`, Registers' load row, breakpoint.
    key(&mut app, KeyCode::Down, KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut app, "frame main never selected", |app| {
        paused_line(app) == Some(1)
    });
    assert_eq!(app.debug.session.as_ref().unwrap().selected_frame(), 1);
    app.focus_pane(pane);
    key(&mut app, KeyCode::Down, KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut app, "point never expanded", |app| {
        screen(app).contains("y = 2")
    });
    // `x` and `y` take no Enter: the next row is Registers' load row.
    key(&mut app, KeyCode::Down, KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    wait(&mut app, "registers never loaded", |app| {
        screen(app).contains("rip = 0x1")
    });
}

/// The Sessions tab names what runs for a local workspace too, as for one on a host.
#[test]
fn a_local_debugger_is_listed_with_the_sessions() {
    let (mut app, _main) = debug_app("listed");
    let listed = |app: &App| app.attached_rows().iter().any(|r| r.kind == "debugger");
    assert!(!listed(&app));
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    assert!(listed(&app));
}

#[test]
fn a_debugger_that_cannot_start_says_so() {
    let (mut app, main) = debug_app("nostart");
    app.debug.spawn = |_, _, _| Err(std::io::Error::other("No such file or directory"));
    breakpoint_at(&mut app, &main, 2);
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    assert_eq!(
        notice(&app),
        "cannot start the debugger (gdb -q -i dap): No such file or directory"
    );
    assert!(app.debug.session.is_none());
}

/// The app with gdb's own adapter on a Rust program built here: F9 in the editor, `debug`,
/// the pause shown in the editor and the pane, a step, and the end. Needs gdb 14+ and rustc.
#[test]
#[ignore = "needs gdb 14+ and rustc"]
fn the_app_debugs_a_real_program_with_gdb() {
    let root = scratch("gdb");
    let source = root.join("src").join("main.rs");
    std::fs::write(
        &source,
        "fn add(a: u32, b: u32) -> u32 {\n    let sum = a + b;\n    sum\n}\n\nfn main() {\n    \
         let x = 2;\n    let y = add(x, 3);\n    println!(\"sum is {y}\");\n}\n",
    )
    .unwrap();
    let program = root.join("prog");
    let built = std::process::Command::new("rustc")
        .args(["-g", "-o"])
        .arg(&program)
        .arg(&source)
        .status()
        .expect("run rustc");
    assert!(built.success());

    let mut app = App::new_with_root(&root);
    let (_run, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    app.debug.spawn = crate::debug::spawn_here;
    app.open_file(source.clone());
    wait(&mut app, "the file never opened", |app| {
        app.panes
            .values()
            .any(|p| p.open_file_text(&source).is_some())
    });
    breakpoint_at(&mut app, &source, 2);
    app.execute("debug.start", vec!["prog".into()]).unwrap();
    let start = Instant::now();
    while !screen(&mut app).contains("b: u32 = 3") {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "never paused in add: {}",
            screen(&mut app)
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    let shown = screen(&mut app);
    assert!(
        shown.contains("paused (breakpoint) at main.rs:2"),
        "{shown}"
    );
    assert!(shown.contains("a: u32 = 2"), "{shown}");
    // rustc names the crate after the file: `main`.
    assert!(shown.contains("main::add src/main.rs:2"), "{shown}");
    assert!(shown.contains("main::main src/main.rs:8"), "{shown}");
    assert!(shown.contains("(Enter to load)"), "registers wait: {shown}");
    assert!(
        shown
            .lines()
            .any(|l| l.contains("▶ 2     let sum = a + b;")),
        "{shown}"
    );

    key(&mut app, KeyCode::F(10), KeyModifiers::NONE);
    let start = Instant::now();
    while paused_line(&app).is_none_or(|l| l <= 2) {
        assert!(start.elapsed() < Duration::from_secs(60), "never stepped");
        app.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    key(&mut app, KeyCode::F(5), KeyModifiers::NONE);
    let start = Instant::now();
    while !screen(&mut app).contains("the program exited with code 0") {
        assert!(start.elapsed() < Duration::from_secs(60), "never ended");
        app.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(screen(&mut app).contains("sum is 5"));
    let _ = std::fs::remove_dir_all(&root);
}

/// A program on this machine (a language server, the debug adapter) is started by the robotou
/// server: in its folder, talking over its streams, and gone when it is stopped.
#[cfg(unix)]
#[test]
fn a_program_here_is_started_through_the_server() {
    use std::io::{Read as _, Write as _};
    let (run, link) = crate::agent_remote::server_for_tests();
    let start = |argv: &[&str]| {
        let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
        robotou_remote::server_process::start_here(&link, &argv, run.path())
    };
    let mut started = start(&["sh", "-c", "pwd; cat"]).unwrap();
    started.stdin.write_all(b"said\n").unwrap();
    let want = format!("{}\nsaid\n", run.path().canonicalize().unwrap().display());
    let mut got = vec![0; want.len()];
    started.stdout.read_exact(&mut got).unwrap();
    assert_eq!(String::from_utf8_lossy(&got), want);
    assert!(!started.process.ended().unwrap());
    started.process.kill();
    assert_eq!(started.stdout.read(&mut [0; 8]).unwrap(), 0, "it ended");
    assert!(started.process.ended().unwrap());

    let missing = start(&["robotou-no-such-program"]).err().unwrap();
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound, "{missing}");
}
