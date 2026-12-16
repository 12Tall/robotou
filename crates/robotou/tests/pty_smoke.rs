//! Smoke test of the real binary in a pseudo terminal: start, open a file with go-to-file, edit
//! it, save and quit. It checks what a user would see on screen, not internal state. Ignored by
//! default because it depends on the platform's pseudo terminal; CI runs it
//! on Linux and Windows with `cargo test -p robotou --test pty_smoke -- --ignored`.
//!
//! `ROBOTOU_HOME` points the app's config, sessions and logs at a temporary folder.

mod common;

use std::fs;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use common::{run_command_bounded, scratch_dir, stop_server, App, CommandOutcome, TIMEOUT};

#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn inherited_server_directory_is_never_touched() {
    const PROBE: &str = "ROBOTOU_PTY_SENTINEL_PROBE";
    if std::env::var_os(PROBE).is_some() {
        let project = scratch_dir("sentinel-project");
        let home = scratch_dir("sentinel-home");
        fs::write(project.join("file.txt"), "sentinel probe").unwrap();
        let app = App::start(&project, &home, "pty-sentinel-probe", true);
        app.wait_for("file.txt");
        drop(app);
        return;
    }

    let sentinel = scratch_dir("sentinel-server");
    fs::write(sentinel.join("server.lock"), "fake-lock").unwrap();
    fs::write(sentinel.join("server.sock"), "fake-socket").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--ignored",
            "--exact",
            "inherited_server_directory_is_never_touched",
        ])
        .env(PROBE, "1")
        .env("ROBOTOU_SERVER_DIR", &*sentinel);
    let output = match run_command_bounded(&mut command, Instant::now() + TIMEOUT) {
        CommandOutcome::Complete(output) => output,
        CommandOutcome::Uncertain => {
            sentinel.mark_uncertain();
            panic!("sentinel probe did not complete before its deadline");
        }
    };
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read(sentinel.join("server.lock")).unwrap(),
        b"fake-lock"
    );
    assert_eq!(
        fs::read(sentinel.join("server.sock")).unwrap(),
        b"fake-socket"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts the instance owner and routes a second launch in a pseudo terminal"]
fn instance_routes_a_new_folder_and_returns_to_the_unsaved_editor() {
    let first = scratch_dir("owner-project");
    let second = scratch_dir("other-project");
    let home = scratch_dir("instance-home");
    fs::write(first.join("here.txt"), "owner-content\n").unwrap();
    fs::write(second.join("elsewhere.txt"), "other-content\n").unwrap();
    let mut owner = App::start_with(
        &first,
        &home,
        "Owner",
        true,
        &[("ROBOTOU_SINGLE_INSTANCE", std::path::Path::new("1"))],
    );
    owner.wait_for("here.txt");
    owner.send(b"\x1bn");
    owner.wait_for("Search everywhere");
    owner.send(b"here");
    owner.wait_gone("loading");
    owner.send(b"\r");
    owner.wait_for("owner-content");
    owner.send(b"draft-");
    owner.wait_for("draft-owner-content");
    let route = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_robotou"))
            .args(args)
            .current_dir(&second)
            .env("ROBOTOU_HOME", &home)
            .env("ROBOTOU_SERVER_DIR", home.join("run"))
            .env("ROBOTOU_SINGLE_INSTANCE", "1")
            .output()
            .unwrap()
    };
    let response = route(&["--session", "Other"]);
    assert!(response.status.success(), "{response:?}");
    owner.wait_for("elsewhere.txt");
    owner.wait_gone("draft-owner-content");
    assert!(!route(&["--session", "OWNER", "--fresh"]).status.success());
    owner.send(b"\x1bq");
    owner.wait_for("Close session Other?");
    owner.send(b"y");
    owner.wait_for("draft-owner-content");
    owner.quit();
    assert!(owner.wait_exit());
    assert_eq!(
        fs::read_to_string(first.join("here.txt")).unwrap(),
        "owner-content\n"
    );
}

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
    app.quit();
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);

    // Quitting saves the session; finding it here shows the app honoured ROBOTOU_HOME.
    let session_file = home
        .join("data")
        .join("sessions")
        .join(format!("{session}.json"));
    let session_saved = session_file.is_file();
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert!(session_saved, "no session at {}", session_file.display());
}

#[test]
#[ignore = "starts two independent hosted editors in pseudo terminals"]
fn hosted_clients_browse_independently_and_restore_their_own_cursors() {
    let project = scratch_dir("host-browser");
    let home = scratch_dir("host-browser-home");
    fs::create_dir(project.join("nested")).unwrap();
    let alpha = project.join("alpha.txt");
    let beta = project.join("nested/beta.txt");
    fs::write(&alpha, "first-body\n").unwrap();
    fs::write(&beta, "second-body\n").unwrap();
    let join = |device: &str| {
        App::start_args(
            &project,
            &home,
            &["collab", "work", ".", "alpha.txt", "--device", device],
            &[],
        )
    };
    let mut desk = join("desk");
    desk.wait_for("first-body");
    let mut laptop = join("laptop");
    desk.wait_for("Devices: 2");
    desk.send(b"\x1bOQ");
    desk.wait_for("You: desk");
    desk.wait_for("laptop");
    desk.send(b"\x1b");
    desk.wait_gone("You: desk");
    desk.send(b"from-");
    laptop.wait_for("from-first-body");
    desk.send(b"\x0f");
    desk.wait_for("nested");
    desk.send(b"nest\r");
    desk.wait_for("beta.txt");
    desk.send(b"beta\rother-");
    desk.wait_for("other-second-body");
    laptop.wait_for("from-first-body");
    desk.send(b"\x13");
    desk.wait_for("Saved");
    assert_eq!(fs::read_to_string(&beta).unwrap(), "other-second-body\n");
    assert_eq!(fs::read_to_string(&alpha).unwrap(), "first-body\n");
    desk.send(b"\x1b[17~here-");
    laptop.wait_for("from-here-first-body");
    laptop.send(b"\x13");
    desk.wait_for("Saved");
    assert_eq!(
        fs::read_to_string(&alpha).unwrap(),
        "from-here-first-body\n"
    );
    assert_eq!(fs::read_to_string(&beta).unwrap(), "other-second-body\n");
    for editor in [&mut desk, &mut laptop] {
        editor.send(b"\x1bq");
        editor.wait_for("Leave this view?");
        editor.send(b"y");
        assert!(editor.wait_exit());
    }
}

#[test]
#[ignore = "starts independent editors and a shared host daemon in pseudo terminals"]
fn hosted_draft_survives_the_first_editor_and_can_be_saved_by_the_second() {
    let project = scratch_dir("host-project");
    let home = scratch_dir("host-home");
    let file = project.join("notes.txt");
    fs::write(&file, "original\n").unwrap();
    let join = |device: &str| {
        App::start_args(
            &project,
            &home,
            &["collab", "work", ".", "notes.txt", "--device", device],
            &[],
        )
    };
    let mut first = join("desk");
    first.wait_for("original");
    let mut second = join("laptop");
    second.wait_for("Devices: 2");
    first.send(b"shared-");
    second.wait_for("shared-original");
    second.wait_for("Not saved");
    assert_eq!(fs::read_to_string(&file).unwrap(), "original\n");
    first.send(b"\x1bq");
    first.wait_for("Draft only in host memory");
    first.send(b"y");
    assert!(first.wait_exit());
    // The two processes have distinct cursors. Move to the start regardless
    // of how an insertion at this client's exact position was anchored.
    second.send(b"\x1b[Hafter-");
    second.wait_for("after-shared-original");
    second.send(b"\x13");
    second.wait_for("Saved");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "after-shared-original\n"
    );
    second.send(b"unsaved-");
    second.wait_for("Not saved");
    let mut returning = join("desk");
    returning.wait_for("after-unsaved-shared-original");
    returning.wait_for("Not saved");
    returning.send(b"\x13");
    second.wait_for("Saved");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "after-unsaved-shared-original\n"
    );
    for app in [&mut second, &mut returning] {
        app.send(b"\x1bq");
        app.wait_for("Leave this view?");
        app.send(b"y");
        assert!(app.wait_exit());
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts two instances of the binary in separate pseudo terminals"]
fn named_peer_joins_unsaved_text_without_moving_the_owner_cursor_or_saving() {
    let project = scratch_dir("live-project");
    let home = scratch_dir("live-home");
    let file = project.join("notes.txt");
    fs::write(&file, "original-text\n").unwrap();
    let mut owner = App::start(&project, &home, "LiveWork", true);
    owner.wait_for("notes.txt");
    owner.send(b"\x1bn");
    owner.wait_for("Search everywhere");
    owner.send(b"notes");
    owner.wait_gone("loading");
    owner.send(b"\r");
    owner.wait_for("original-text");
    owner.send(b"owner-");
    owner.wait_for("owner-original-text");

    let mut peer = App::start(&project, &home, "livework", false);
    peer.wait_for("owner-original-text");
    peer.wait_for("Save in the original window");
    peer.send(b"peer-");
    owner.wait_for("peer-owner-original-text");
    // The owner's cursor still points to the start of the original text.
    owner.send(b"here-");
    peer.wait_for("peer-owner-here-original-text");
    peer.send(b"\x1bq");
    peer.wait_for("Leave this view?");
    peer.send(b"y");
    assert!(peer.wait_exit(), "{}", peer.contents());
    assert_eq!(fs::read_to_string(&file).unwrap(), "original-text\n");
    owner.send(b"\x13");
    let start = Instant::now();
    while fs::read_to_string(&file).unwrap() != "peer-owner-here-original-text\n" {
        assert!(start.elapsed() < TIMEOUT, "{}", owner.contents());
        thread::sleep(Duration::from_millis(40));
    }
    owner.quit();
    assert!(owner.wait_exit());
    let sessions = home.join("data/sessions");
    let files: Vec<_> = fs::read_dir(sessions)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].ends_with("LiveWork.json"));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts two instances of the binary in separate pseudo terminals"]
fn named_peer_keeps_input_after_f6_and_keeps_a_disconnected_draft() {
    let project = scratch_dir("switch-project");
    let home = scratch_dir("switch-home");
    for name in ["alpha", "bravo"] {
        fs::write(
            project.join(format!("{name}.txt")),
            format!("{name}-body\n"),
        )
        .unwrap();
    }
    let mut owner = App::start(&project, &home, "switch", true);
    owner.wait_for("alpha.txt");
    for name in ["alpha", "bravo"] {
        owner.send(b"\x1bn");
        owner.wait_for("Search everywhere");
        owner.send(name.as_bytes());
        owner.wait_gone("loading");
        owner.send(b"\r");
        owner.wait_for(&format!("{name}-body"));
    }
    let mut peer = App::start(&project, &home, "switch", false);
    peer.wait_for("bravo-body");
    // F6 and the immediately following text arrive in the same terminal read.
    peer.send(b"\x1b[17~switch-");
    peer.wait_for("switch-alpha-body");
    peer.send(b"\x1b[17~");
    peer.wait_for("bravo-body");
    peer.send(b"\x1b[17~");
    peer.wait_for("switch-alpha-body");
    owner.quit();
    assert!(owner.wait_exit());
    peer.wait_for("Disconnected");
    peer.send(b"local-");
    peer.wait_for("local-switch-alpha-body");
    peer.send(b"\x1bq");
    peer.wait_for("lose unsynced edits?");
    peer.send(b"\r");
    peer.wait_for("Disconnected");
    peer.wait_for("local-switch-alpha-body");
    peer.send(b"\x1bq");
    peer.wait_for("lose unsynced edits?");
    peer.send(b"y");
    assert!(peer.wait_exit());
    assert_eq!(
        fs::read_to_string(project.join("alpha.txt")).unwrap(),
        "alpha-body\n"
    );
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
    app.quit();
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
    app.quit();
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let after = fs::read_to_string(&session_file).unwrap();
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert_eq!(after, remote, "the remote session was written over");
}

/// `robotou --fresh` while another robotou has the last session open: the current folder's
/// session starts fresh, and the busy session and the last-session marker are left as they were.
#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn a_fresh_start_beside_a_busy_last_session_resets_the_folder_session() {
    let project = scratch_dir("fresh-project");
    let home = scratch_dir("fresh-home");
    fs::write(project.join("seeded.txt"), "seeded-tab-marker\n").unwrap();
    let sessions = home.join("data").join("sessions");
    // A session's tabs and panes, from its saved file.
    let layout = |text: &str| -> serde_json::Value {
        let json: serde_json::Value = serde_json::from_str(text).expect("a session file");
        serde_json::json!([json["tabs"], json["panes"]])
    };
    let folder_file = || {
        fs::read_dir(&sessions)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with("folder-") && name.ends_with(".json")
            })
            .expect("the folder's session was saved")
    };

    // A new workspace in the folder, as the fresh start below should give again.
    let mut app = App::start_args(&project, &home, &["."], &[]);
    app.wait_for("seeded.txt");
    app.quit();
    assert!(app.wait_exit(), "first run failed:\n{}", app.contents());
    drop(app);
    let new_layout = layout(&fs::read_to_string(folder_file()).unwrap());

    // The folder's own session, saved with seeded.txt open.
    let mut app = App::start_args(&project, &home, &["."], &[]);
    app.wait_for("seeded.txt");
    app.send(b"\x1bn");
    app.wait_for("Search everywhere");
    app.send(b"seeded");
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("seeded-tab-marker");
    app.quit();
    assert!(app.wait_exit(), "seeding run failed:\n{}", app.contents());
    drop(app);
    let folder_file = folder_file();
    let seeded = fs::read_to_string(&folder_file).unwrap();
    assert!(seeded.contains("seeded.txt"), "{seeded}");
    assert_ne!(
        layout(&seeded),
        new_layout,
        "the seeded editor was not saved"
    );

    // The last session, `busy`, is held open by another robotou.
    let busy_file = sessions.join("busy.json");
    fs::write(&busy_file, &seeded).unwrap();
    let marker = home.join("data").join("last-session");
    fs::write(&marker, "busy").unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sessions.join("busy.lock"))
        .unwrap();
    lock.try_lock().unwrap();

    let mut app = App::start_args(&project, &home, &["--fresh"], &[]);
    app.wait_for("session busy is open in another robotou");
    app.wait_for("seeded.txt");
    let started = app.contents();
    assert!(
        !started.contains("seeded-tab-marker"),
        "the old editor was restored:\n{started}"
    );
    app.quit();
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    assert!(succeeded, "robotou --fresh exited with an error:\n{screen}");

    let fresh = fs::read_to_string(&folder_file).unwrap();
    assert!(
        !fresh.contains("seeded.txt"),
        "the folder session was not reset:\n{fresh}"
    );
    assert_eq!(layout(&fresh), new_layout, "not a new workspace:\n{fresh}");
    assert_eq!(
        fs::read_to_string(&busy_file).unwrap(),
        seeded,
        "the busy session was written"
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), "busy");
    drop(lock);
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
    assert!(
        stop_server(
            &home.join("run"),
            &home,
            &home.join("tmp"),
            Instant::now() + Duration::from_secs(10),
        ),
        "the server did not stop"
    );
    shows_new(&mut app, "second");
    app.quit();
    let succeeded = app.wait_exit();
    drop(app);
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
    app.wait_for("Temporary terminals will close.");
    assert!(!app.contents().contains("Keep running"));
    app.send(b"y");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    // Make the deliberately invalid placement inspectable for teardown: a missing lock in this
    // now-valid owned directory is confirmed absence, unlike the earlier NotADirectory error.
    fs::remove_file(&file).unwrap();
    fs::create_dir_all(&nowhere).unwrap();
    drop(app);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts a real Bash and a simulated inline agent in a pseudo terminal"]
fn leaving_an_inline_agent_restores_the_shell_output() {
    let project = scratch_dir("agent-project");
    let home = scratch_dir("agent-home");
    // Real readline, prompt hooks and terminal modes, without a model or credentials.
    fs::write(
        home.join(".bashrc"),
        r#"
PS1='fixture$ '
pi() {
    printf '\e[?2004h\e[?25l'
    printf 'temporary-ui-%s\n' {1..50}
    read -r reply
    printf '\e[?25h\e[?2004l'
}
claude() { printf 'printed-result\n'; }
"#,
    )
    .unwrap();
    let env = [
        ("SHELL", std::path::Path::new("/bin/bash")),
        ("HOME", &*home),
    ];
    let mut app = App::start_with(&project, &home, "agent", true, &env);
    app.send(b"\x1b[24;3~");
    app.wait_for("fixture$");
    app.send(b"claude -p hello\r");
    app.wait_for("printed-result");
    app.send(b"pi\r");
    app.wait_for("temporary-ui-50");
    app.send(b"\r");
    app.wait_gone("temporary-ui-50");
    app.wait_for("printed-result");
    app.send(b"echo still-\"\"usable\r");
    app.wait_for("still-usable");

    // Detach while the agent is running. Keep the first test fixture alive:
    // dropping it would stop the server that owns the checkpoint.
    app.send(b"pi\r");
    app.wait_for("temporary-ui-50");
    app.send(b"\x1bq");
    app.wait_for("Keep running");
    app.send(b"k");
    assert!(app.wait_exit());
    let mut joined = App::start_with(&project, &home, "agent", false, &env);
    joined.wait_for("temporary-ui-50");
    // Restoring a workspace starts in the editor. Focus the visible terminal.
    joined.send(b"\x1b[<0;48;23M\x1b[<0;48;23m");
    joined.send(b"\r");
    joined.wait_gone("temporary-ui-50");
    joined.wait_for("still-usable");
    joined.send(b"echo after-\"\"reattach\r");
    joined.wait_for("after-reattach");
    joined.quit();
    assert!(joined.wait_exit());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn alt_q_does_not_leave_queued_mouse_motion_for_the_shell() {
    use std::io::{BufRead, BufReader};
    let project = scratch_dir("mouse-project");
    let home = scratch_dir("mouse-home");
    fs::write(project.join("ready.txt"), "").unwrap();
    let mut app = App::start(&project, &home, "mouse", true);
    app.wait_for("ready.txt");
    let input = app.shell_input();
    app.send(b"\x1bq");
    app.wait_for("Quit robotou?");
    app.send(b"\r");
    app.wait_gone("Quit robotou?");
    app.send(b"\x1bq");
    app.wait_for("Quit robotou?");
    // More than one crossterm read: some reports are still queued in the tty at Alt+Q.
    app.send(format!("\x1bq{}", "\x1b[<35;165;41M".repeat(220)).as_bytes());
    assert!(app.wait_exit());
    app.send(b"next command\n");
    let line =
        common::run_cleanup_bounded("read-shell-input", Instant::now() + TIMEOUT, move || {
            BufReader::new(input).lines().next().unwrap().unwrap()
        });
    assert_eq!(line.as_deref(), Some("next command"));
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
    app.quit();
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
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
    // The file is written as the session starts. Checked apart from completion, so a failure
    // says which of the two went wrong.
    let saved = home
        .join("data")
        .join("sessions")
        .join(format!("{session}.json"));
    let since = Instant::now();
    while !saved.is_file() && since.elapsed() < TIMEOUT {
        thread::sleep(Duration::from_millis(20));
    }
    let written = saved.is_file();
    // Completion gives the filesystem a fixed 50 ms, by design: on a busy machine (a CI runner
    // starting robotou at the same time) one request can run out of it and offer nothing. Each
    // attempt has its own budget; the session must be offered while robotou runs.
    let mut attempts = Vec::new();
    if written {
        for _ in 0..5 {
            let mut completion = std::process::Command::new(env!("CARGO_BIN_EXE_robotou"));
            completion
                .args(["__complete", "--groups", "1", "--", "--session", ""])
                .env_remove(robotou_core::config::HOME_ENV)
                .env_remove("ROBOTOU_SERVER_DIR")
                .env(robotou_core::config::HOME_ENV, &home)
                .env("ROBOTOU_SERVER_DIR", home.join("run"))
                .env("TMPDIR", home.join("tmp"));
            #[cfg(windows)]
            completion
                .env("TEMP", home.join("tmp"))
                .env("TMP", home.join("tmp"));
            let output = match run_command_bounded(&mut completion, Instant::now() + TIMEOUT) {
                CommandOutcome::Complete(output) => output,
                CommandOutcome::Uncertain => {
                    home.mark_uncertain();
                    panic!("completion command did not complete before its deadline");
                }
            };
            assert!(output.status.success(), "{output:?}");
            let offered = String::from_utf8_lossy(&output.stdout).into_owned();
            let found = offered
                .lines()
                .any(|line| line.split('\t').next() == Some(session.as_str()));
            attempts.push(offered);
            if found {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
    }
    app.quit();
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    assert!(succeeded, "robotou exited with an error:\n{screen}");
    assert!(
        written,
        "{} was not written while robotou runs:\n{screen}",
        saved.display()
    );
    assert!(
        attempts.last().is_some_and(|offered| offered
            .lines()
            .any(|line| line.split('\t').next() == Some(session.as_str()))),
        "{session} is not offered in {} attempts: {attempts:?}",
        attempts.len()
    );
}
