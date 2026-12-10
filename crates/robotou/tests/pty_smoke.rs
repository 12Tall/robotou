//! Smoke test of the real binary in a pseudo terminal: start, open a file with go-to-file, edit
//! it, save and quit. It checks what a user would see on screen, not internal state. Ignored by
//! default because it depends on the platform's pseudo terminal; CI runs it
//! on Linux and Windows with `cargo test -p robotou --test pty_smoke -- --ignored`.
//!
//! `ROBOTOU_HOME` points the app's config, sessions and logs at a temporary folder.

mod common;

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use common::{scratch_dir, App, TIMEOUT};

#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn open_edit_save_and_quit() {
    let project = scratch_dir("project");
    let home = scratch_dir("home");
    let file = project.join("notes.txt");
    fs::write(&file, "pty-smoke-marker\n").unwrap();
    let session = format!("pty-smoke-{}", std::process::id());

    let mut app = App::start(&project, &home, &session, true);
    // Go to file (Alt+N), pick notes.txt, and check its text is shown in the editor.
    app.wait_for("notes.txt");
    app.send(b"\x1bn");
    app.wait_for("Search everywhere");
    app.send(b"notes");
    // The file list loads in the background; Enter before it arrives would pick nothing.
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("pty-smoke-marker");

    // Type at the start of the file, save with Ctrl+S, and quit with Alt+Q.
    app.send(b"edited-");
    app.wait_for("edited-pty-smoke-marker");
    app.send(b"\x13");
    let saved = Instant::now();
    while fs::read_to_string(&file).unwrap() != "edited-pty-smoke-marker\n" {
        assert!(
            saved.elapsed() < TIMEOUT,
            "the file was not saved:\n{}",
            app.contents()
        );
        thread::sleep(Duration::from_millis(50));
    }
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);

    // Quitting saves the session; finding it here shows the app honoured ROBOTOU_HOME.
    let session_file = home
        .join("data")
        .join("sessions")
        .join(format!("{session}.json"));
    let session_saved = session_file.is_file();
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert!(session_saved, "no session at {}", session_file.display());
}

#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn a_remote_session_is_refused_and_left_as_it_was() {
    let project = scratch_dir("remote-project");
    let home = scratch_dir("remote-home");
    fs::write(project.join("local.txt"), "").unwrap();
    let session = format!("pty-remote-{}", std::process::id());
    let session_file = home
        .join("data")
        .join("sessions")
        .join(format!("{session}.json"));

    // A real session file, then marked as a remote workspace.
    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("local.txt");
    app.send(b"\x1bq");
    assert!(app.wait_exit(), "first run failed:\n{}", app.contents());
    drop(app);
    let mut json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&session_file).unwrap()).unwrap();
    json["target"] = serde_json::json!({ "kind": "ssh", "host": "dev", "root": "/srv/project" });
    let remote = serde_json::to_string_pretty(&json).unwrap();
    fs::write(&session_file, &remote).unwrap();

    // Loading it must not show it as a local workspace, and quitting must not save over it.
    let mut app = App::start(&project, &home, &session, false);
    app.wait_for("remote workspace");
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let after = fs::read_to_string(&session_file).unwrap();
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert_eq!(after, remote, "the remote session was written over");
}

/// The tree of the folder robotou was started in shows files made by other programs, also after
/// the robotou server, which watches for it, was stopped and had to be started again.
#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn the_tree_follows_changes_also_after_the_server_went() {
    let project = scratch_dir("watch-project");
    let home = scratch_dir("watch-home");
    fs::write(project.join("there.txt"), "").unwrap();
    let session = format!("pty-watch-{}", std::process::id());
    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("there.txt");
    // The watch starts in the background: a file made before it has is not seen.
    let shows_new = |app: &mut App, name: &str| {
        let since = Instant::now();
        for n in 0.. {
            fs::write(project.join(format!("{name}{n}")), "").unwrap();
            thread::sleep(Duration::from_millis(500));
            if app.contents().contains(name) {
                return;
            }
            assert!(
                since.elapsed() < Duration::from_secs(40),
                "{name} is not shown:\n{}",
                app.contents()
            );
        }
    };
    shows_new(&mut app, "first");
    let stopped = std::process::Command::new(env!("CARGO_BIN_EXE_robotou"))
        .args(["server", "stop"])
        .env("ROBOTOU_HOME", &home)
        .output()
        .unwrap();
    assert!(stopped.status.success(), "{stopped:?}");
    shows_new(&mut app, "second");
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    drop(app);
    let _ = std::process::Command::new(env!("CARGO_BIN_EXE_robotou"))
        .args(["server", "stop"])
        .env("ROBOTOU_HOME", &home)
        .output();
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded);
}

/// Where the robotou server cannot run apart (its folder cannot be made), robotou says so, shows the
/// files, and a terminal still opens and runs commands.
#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn a_terminal_opens_where_no_server_can_run_apart() {
    let project = scratch_dir("no-server-project");
    let home = scratch_dir("no-server-home");
    fs::write(project.join("there.txt"), "").unwrap();
    // A folder cannot be made in a file.
    let file = home.join("file");
    fs::write(&file, "").unwrap();
    let session = format!("pty-no-server-{}", std::process::id());
    let nowhere = file.join("run");
    let env = [("ROBOTOU_SERVER_DIR", nowhere.as_path())];
    let mut app = App::start_with(&project, &home, &session, true, &env);
    app.wait_for("end with robotou");
    app.wait_for("there.txt");
    // Alt+F12: the terminal. What is typed before the shell reads is kept for it.
    app.send(b"\x1b[24;3~");
    app.wait_for(" terminal ");
    app.send(b"echo made > made.txt\r");
    let made = project.join("made.txt");
    let since = Instant::now();
    while !made.is_file() {
        assert!(
            since.elapsed() < TIMEOUT,
            "the terminal ran nothing:\n{}",
            app.contents()
        );
        thread::sleep(Duration::from_millis(50));
    }
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}

/// A program in the terminal that copies with OSC 52 (as Claude Code does after a selection)
/// reaches the clipboard: the status line says so and, without a system clipboard, robotou passes
/// the copy on to the outer terminal.
#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn a_copy_from_a_program_in_the_terminal_reaches_the_clipboard() {
    let project = scratch_dir("osc52-project");
    let home = scratch_dir("osc52-home");
    // "copied from a program", base64; printed by the shell as the program's output.
    let data = "Y29waWVkIGZyb20gYSBwcm9ncmFt";
    fs::write(project.join("copy.txt"), format!("\x1b]52;c;{data}\x07")).unwrap();
    let session = format!("pty-osc52-{}", std::process::id());
    // No display: the system clipboard cannot open (a Unix setting; Windows has its own).
    let none = std::path::Path::new("");
    let env = [("DISPLAY", none), ("WAYLAND_DISPLAY", none)];
    let mut app = App::start_with(&project, &home, &session, true, &env);
    app.wait_for("copy.txt");
    // Alt+F12: the terminal.
    app.send(b"\x1b[24;3~");
    app.wait_for(" terminal ");
    if cfg!(windows) {
        app.send(b"type copy.txt\r");
    } else {
        app.send(b"cat copy.txt\r");
    }
    app.wait_for("copied 21 characters");
    let copies = app.copies();
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    // Windows has a system clipboard on the CI machine; elsewhere the copy goes to this terminal.
    if !cfg!(windows) {
        assert_eq!(
            copies,
            [data],
            "the outer terminal got other copies:\n{screen}"
        );
    }
}

/// A session started under a new name is offered by `robotou --session <Tab>` in another shell
/// while it runs, not only once it quits.
#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn a_new_session_is_completed_while_it_runs() {
    let project = scratch_dir("new-session-project");
    let home = scratch_dir("new-session-home");
    fs::write(project.join("there.txt"), "").unwrap();
    let session = format!("pty-new-{}", std::process::id());
    let mut app = App::start(&project, &home, &session, false);
    app.wait_for("there.txt");
    let offered = std::process::Command::new(env!("CARGO_BIN_EXE_robotou"))
        .args(["__complete", "--groups", "1", "--", "--session", ""])
        .env(robotou_core::config::HOME_ENV, &home)
        .output()
        .unwrap();
    let offered = String::from_utf8_lossy(&offered.stdout).into_owned();
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert!(
        offered
            .lines()
            .any(|line| line.split('\t').next() == Some(session.as_str())),
        "{session} is not offered: {offered:?}"
    );
}
