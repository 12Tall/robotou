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

#[cfg(target_os = "linux")]
#[test]
#[ignore = "exercises launch, rename and a local shell in a real pseudo terminal"]
fn named_launch_restores_the_folder_and_terminal_after_a_workspace_change() {
    let project = scratch_dir("cli-project");
    let home = scratch_dir("cli-home");
    let child = project.join("child");
    fs::create_dir(&child).unwrap();
    fs::write(project.join("outer.txt"), "").unwrap();
    fs::write(child.join("inner.txt"), "").unwrap();
    let start = |args: &[&str]| App::start_args(&project, &home, args, &[]);
    let mut app = start(&["--session", "Before"]);
    app.wait_for("outer.txt");
    app.send(b"\x1ba");
    app.send(b"workspace open child\r");
    app.wait_for("inner.txt");
    app.send(b"\x1ba");
    app.send(b"session prev\r");
    app.wait_for("outer.txt");
    app.send(b"\x1ba");
    app.send(b"session rename Before After\r");
    app.wait_for("◆ After");
    app.send(b"\x1bq");
    app.wait_for("Close session After?");
    app.send(b"y");
    app.wait_for("inner.txt");
    app.send(b"\x1bq");
    app.wait_for("Quit robotou?");
    app.send(b"y");
    assert!(app.wait_exit());

    let mut restored = start(&["--session", "after"]);
    restored.wait_for("outer.txt");
    restored.send(b"\x1ba");
    restored.send(b"term run pwd > actual.txt\r");
    let deadline = Instant::now() + TIMEOUT;
    while !fs::read_to_string(project.join("actual.txt")).is_ok_and(|value| value.ends_with('\n'))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(project.join("actual.txt"))
            .unwrap()
            .trim(),
        project.to_str().unwrap()
    );
    restored.quit();
    assert!(restored.wait_exit());
    let mut explicit = start(&["."]);
    explicit.wait_for("outer.txt");
    explicit.quit();
    assert!(explicit.wait_exit());
}

#[test]
#[ignore = "uses a real pseudo terminal and an isolated session directory"]
fn session_manager_saves_renames_and_deletes_without_command_input() {
    let project = scratch_dir("manage-project");
    let home = scratch_dir("manage-home");
    let mut app = App::start(&project, &home, "starter", false);
    app.wait_for("Manage sessions…");
    app.send(b"\x1bo");
    app.wait_for("Session manager");
    app.send(b"\x13"); // Ctrl+S
    app.wait_for("Save current session as");
    app.send(b"active\r");
    app.wait_for("active (open)");
    app.send(b"\x1b[C\x1b[C"); // Saved
    app.wait_for("Del Delete");
    app.send(b"\x1bOQ"); // F2
    app.wait_for("Rename session");
    app.send(b"archived\r");
    app.wait_for("archived");
    app.send(b"\x1b[3~");
    app.wait_for("Delete session archived?");
    app.send(b"y");
    app.wait_for("Session manager");
    app.send(b"\x1b");
    app.quit();
    assert!(app.wait_exit());
    let sessions = home.join("data/sessions");
    assert!(!sessions.join("archived.json").exists());
    assert!(!sessions.join("starter.json").exists());
    assert!(sessions.join("active.json").is_file());
}

#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn plain_launch_after_forgetting_the_current_folder_uses_the_default_session() {
    let project = scratch_dir("forget-project");
    let other = scratch_dir("other-project");
    let home = scratch_dir("forget-home");
    fs::write(project.join("original.txt"), "").unwrap();
    fs::write(other.join("fallback.txt"), "").unwrap();
    let mut app = App::start_args(&project, &home, &["."], &[]);
    app.wait_for("original.txt");
    app.send(b"\x1bo");
    app.wait_for("Session manager");
    app.send(b"\x1b[D"); // All → Recent
    app.wait_for("Del Remove");
    app.send(b"forget-project");
    app.send(b"\x1b[B"); // Move focus out of the search field.
    app.send(b"\x1b[3~");
    app.wait_for("No matches");
    app.send(b"\x1b"); // Clear search.
    app.send(b"\x1b"); // Close manager.
    app.quit();
    assert!(app.wait_exit());
    let marker = home.join("data/last-session");
    assert!(
        !marker.exists(),
        "still restoring {:?}",
        fs::read_to_string(&marker)
    );

    let mut plain = App::start_args(&other, &home, &[], &[]);
    plain.wait_for("fallback.txt");
    plain.quit();
    assert!(plain.wait_exit());
    assert_eq!(fs::read_to_string(marker).unwrap(), "default");
}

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
fn wait_for_draft(home: &std::path::Path, app: &App, min_bytes: u64) -> std::path::PathBuf {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(file) = fs::read_dir(home.join("data/drafts"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|f| f.path())
            .find(|p| {
                p.extension().is_some_and(|ext| ext == "sealed")
                    && p.metadata().is_ok_and(|m| m.len() >= min_bytes)
            })
        {
            return file;
        }
        assert!(Instant::now() < deadline, "{}", app.contents());
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "saves an untitled tab then recovers two others after a forced exit"]
fn untitled_tabs_save_and_recover_as_separate_new_files() {
    use std::os::unix::fs::PermissionsExt;
    let project = scratch_dir("untitled-project");
    let home = scratch_dir("untitled-home");
    let key = home.join("draft.key");
    fs::write(&key, [77; 32]).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let start = || {
        App::start_args(
            &project,
            &home,
            &["--session", "Notes"],
            &[("ROBOTOU_DRAFT_KEY_FILE", &key)],
        )
    };
    fs::write(project.join("start.txt"), "start-here").unwrap();
    let mut first = start();
    first.wait_for("start.txt");
    first.send(b"\x1bn");
    first.wait_for("Search everywhere");
    first.send(b"start");
    first.wait_gone("loading");
    first.send(b"\r");
    first.wait_for("start-here");
    first.send(b"\x1bt");
    first.send(b"first-save\x13");
    first.wait_for("save-new");
    let initial = wait_for_draft(&home, &first, 1);
    first.send(b"my notes.txt\r");
    first.wait_for("Create this file in the workspace root?");
    let saved = project.join("my notes.txt");
    assert!(!saved.exists());
    first.send(b"y");
    // The transient status can be hidden on narrow screens. Check the durable result.
    let deadline = Instant::now() + TIMEOUT;
    while initial.exists() {
        assert!(Instant::now() < deadline, "{}", first.contents());
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read_to_string(&saved).unwrap(), "first-save");
    first.send(b"-again\x13");
    let deadline = Instant::now() + TIMEOUT;
    while fs::read_to_string(&saved).unwrap() != "first-save-again" {
        assert!(Instant::now() < deadline, "{}", first.contents());
        thread::sleep(Duration::from_millis(50));
    }
    first.send(b"\x1bt");
    first.send(b"\x1b[200~private-one\x1b[201~");
    first.wait_for("private-one");
    let packet = wait_for_draft(&home, &first, 1);
    let first_size = fs::metadata(&packet).unwrap().len();
    first.send(b"\x1bt");
    first.send(b"\x1b[200~private-two\x1b[201~");
    first.wait_for("private-two");
    wait_for_draft(&home, &first, first_size + 1);
    first.kill_display();
    assert!(!String::from_utf8_lossy(&fs::read(&packet).unwrap()).contains("private-"));
    assert!(!fs::read_to_string(home.join("data/sessions/Notes.json"))
        .unwrap()
        .contains("private-"));
    let taken = project.join("untitled-1.recovered");
    fs::write(&taken, "existing").unwrap();
    let mut second = start();
    second.wait_for("Saved editor drafts");
    second.send(b"\x1ba");
    second.send(b"session recover\r");
    second.wait_for("Untitled #1");
    second.wait_for("Untitled #2");
    second.send(b"y");
    second.wait_for("private-two");
    let one = project.join("untitled-1.recovered-2");
    let two = project.join("untitled-2.recovered");
    assert!(!one.exists() && !two.exists());
    second.send(b"!\x13");
    second.send(b"\x1ba");
    second.send(b"subtab prev\r");
    second.wait_for("private-one");
    second.send(b"!\x13");
    second.quit();
    assert!(second.wait_exit());
    assert_eq!(fs::read_to_string(one).unwrap(), "private-one!");
    assert_eq!(fs::read_to_string(two).unwrap(), "private-two!");
    assert_eq!(fs::read_to_string(taken).unwrap(), "existing");
    assert!(!packet.exists());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "kills a real editor and recovers its encrypted checkpoint in a new process"]
fn draft_checkpoint_survives_process_loss_without_overwriting_the_original() {
    use std::os::unix::fs::PermissionsExt;
    let project = scratch_dir("draft-project");
    let home = scratch_dir("draft-home");
    let path = project.join("notes.txt");
    let key = home.join("draft.key");
    fs::write(&key, [42; 32]).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&path, "original-body\n").unwrap();
    let start = || {
        App::start_args(
            &project,
            &home,
            &["--session", "Drafts"],
            &[("ROBOTOU_DRAFT_KEY_FILE", &key)],
        )
    };
    let mut first = start();
    first.wait_for("notes.txt");
    first.send(b"\x1bn");
    first.wait_for("Search everywhere");
    first.send(b"notes");
    first.wait_gone("loading");
    first.send(b"\r");
    first.wait_for("original-body");
    first.send(b"\x1b[200~kept-\x1b[201~");
    first.wait_for("kept-original-body");
    let checkpoint = wait_for_draft(&home, &first, 1);
    first.kill_display();
    let packet = fs::read(&checkpoint).unwrap();
    assert!(!String::from_utf8_lossy(&packet).contains("kept-original-body"));
    assert!(!fs::read_to_string(home.join("data/sessions/Drafts.json"))
        .unwrap()
        .contains("kept-original-body"));
    fs::write(&path, "changed-elsewhere\n").unwrap();
    // A different key must neither open the draft nor allow a clean exit to erase it.
    fs::write(&key, [43; 32]).unwrap();
    let mut wrong = start();
    wrong.wait_for("Saved editor drafts");
    wrong.send(b"\x1ba");
    wrong.send(b"session recover\r");
    wrong.wait_for("Cannot unlock drafts");
    wrong.quit();
    assert!(wrong.wait_exit());
    assert_eq!(fs::read(&checkpoint).unwrap(), packet);
    fs::write(&key, [42; 32]).unwrap();
    let mut second = start();
    second.wait_for("Saved editor drafts");
    second.send(b"\x1ba");
    second.send(b"session recover\r");
    second.wait_for("Open as unsaved copies");
    second.send(b"\x1b");
    assert_eq!(fs::read(&checkpoint).unwrap(), packet);
    // The first proposed path is taken while the review is open. A stale Yes
    // cannot silently change the destination or accept a different snapshot.
    second.send(b"\x1ba");
    second.send(b"session recover\r");
    second.wait_for("Open as unsaved copies");
    let copy = project.join("notes.txt.recovered");
    fs::write(&copy, "reserved").unwrap();
    second.send(b"y");
    second.wait_for("Drafts or destinations changed");
    assert_eq!(fs::read(&checkpoint).unwrap(), packet);
    second.send(b"\x1ba");
    second.send(b"session recover\r");
    second.wait_for("Open as unsaved copies");
    second.send(b"y");
    second.wait_for("kept-original-body");
    let dest = project.join("notes.txt.recovered-2");
    assert!(!dest.exists());
    second.send(b"again-\x13");
    let deadline = Instant::now() + TIMEOUT;
    while !dest.exists() {
        assert!(Instant::now() < deadline, "{}", second.contents());
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(dest).unwrap(),
        "kept-again-original-body\n"
    );
    assert_eq!(fs::read_to_string(copy).unwrap(), "reserved");
    assert_eq!(fs::read_to_string(path).unwrap(), "changed-elsewhere\n");
    second.quit();
    assert!(second.wait_exit());
    assert!(!checkpoint.exists());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "exercises live and CLI renames, forks, and deletion with an encrypted draft"]
fn session_identity_follows_renames_but_not_save_as_or_reused_names() {
    use std::os::unix::fs::PermissionsExt;
    let project = scratch_dir("identity-project");
    let home = scratch_dir("identity-home");
    let key = home.join("draft.key");
    fs::write(&key, [31; 32]).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(project.join("sample.txt"), "sample-text").unwrap();
    let start =
        |args: &[&str]| App::start_args(&project, &home, args, &[("ROBOTOU_DRAFT_KEY_FILE", &key)]);
    let cli = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_robotou"))
            .env("ROBOTOU_HOME", &home)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    let file = |name: &str| home.join(format!("data/sessions/{name}.json"));
    let id = |name: &str| {
        robotou_core::session::load_session(&file(name))
            .unwrap()
            .session_id
            .unwrap()
    };
    let mut first = start(&["--session", "From"]);
    first.wait_for("sample.txt");
    let original = id("From");
    first.send(b"\x1bn");
    first.wait_for("Search everywhere");
    first.send(b"sample");
    first.wait_gone("loading");
    first.send(b"\r");
    first.wait_for("sample-text");
    first.send(b"\x1b[200~unsaved-\x1b[201~");
    first.wait_for("unsaved-sample-text");
    let checkpoint = wait_for_draft(&home, &first, 1);
    first.send(b"\x1ba");
    first.send(b"session rename From Work\r");
    first.wait_for("◆ Work");
    first.send(b"\x1ba");
    first.send(b"session save\r");
    first.wait_for("session saved: Work");
    assert_eq!(id("Work"), original);
    first.kill_display();
    cli(&["session", "rename", "Work", "Renamed"]);
    let mut reopened = start(&["--session", "renamed", "--fresh"]);
    reopened.wait_for("Saved editor drafts");
    reopened.send(b"\x1ba");
    reopened.send(b"session recover\r");
    reopened.wait_for("Open as unsaved copies");
    reopened.send(b"\x1b");
    reopened.send(b"\x1ba");
    reopened.send(b"session save Fork\r");
    reopened.wait_for("◆ Fork");
    assert_ne!(id("Fork"), original);
    reopened.send(b"\x1ba");
    reopened.send(b"session recover\r");
    reopened.wait_for("No pending editor drafts");
    reopened.quit();
    assert!(reopened.wait_exit());
    assert_eq!(id("Renamed"), original);
    fs::copy(file("Renamed"), file("Clone")).unwrap();
    let mut clone = start(&["--session", "Clone"]);
    clone.wait_for("◆ Clone");
    assert_eq!(id("Clone"), original);
    // The restored caret can hide the corner notification. Read the durable
    // notice history and check that recovery itself refuses the duplicate.
    clone.send(b"\x1ba");
    clone.send(b"session recover\r");
    clone.send(b"\x1ba");
    clone.send(b"messages\r");
    clone.wait_for("Duplicate session ID");
    clone.quit();
    assert!(clone.wait_exit());
    cli(&["session", "delete", "Clone"]);
    cli(&["session", "delete", "Renamed"]);
    let mut new = start(&["--session", "Renamed"]);
    new.wait_for("◆ Renamed");
    assert_ne!(id("Renamed"), original);
    new.send(b"\x1ba");
    new.send(b"session recover\r");
    new.wait_for("No pending editor drafts");
    new.quit();
    assert!(new.wait_exit());
    assert!(
        checkpoint.exists(),
        "unreviewed checkpoint must not be silently erased"
    );
}

#[cfg(any(target_os = "linux", windows))]
#[test]
#[ignore = "starts a resident owner and reconnects from separate pseudo terminals"]
fn resident_display_resumes_unsaved_text_after_detach_and_client_loss() {
    let project = scratch_dir("resident-project");
    let home = scratch_dir("resident-home");
    let path = project.join("notes.txt");
    fs::write(&path, "base-text\n").unwrap();
    let start = |args: &[&str]| App::start_args(&project, &home, args, &[]);
    let status = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_robotou"))
            .arg("--resident-status")
            .env("ROBOTOU_HOME", &home)
            .output()
            .unwrap()
    };
    let mut first = start(&["--resident", "--session", "Resident", "--fresh"]);
    first.wait_for("notes.txt");
    assert!(String::from_utf8_lossy(&status().stdout).contains("attached"));
    let mut duplicate_owner = start(&["--resident", "--session", "Other", "--fresh"]);
    assert!(!duplicate_owner.wait_exit());
    assert!(!home.join("data/sessions/Other.json").exists());
    let mut duplicate = start(&["--resume"]);
    assert!(
        !duplicate.wait_exit(),
        "an attached client cannot be displaced"
    );
    first.send(b"\x1bn");
    first.wait_for("Search everywhere");
    first.send(b"notes");
    first.wait_gone("loading");
    first.send(b"\r");
    first.wait_for("base-text");
    first.send(b"draft-");
    first.wait_for("draft-base-text");
    first.send(b"\x1b\x04"); // Ctrl+Alt+D
    assert!(first.wait_exit(), "{}", first.contents());
    assert!(String::from_utf8_lossy(&status().stdout).contains("detached"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "base-text\n");
    let session = fs::read_to_string(home.join("data/sessions/Resident.json")).unwrap();
    assert!(
        !session.contains("draft-base-text"),
        "the editor draft belongs in memory"
    );
    let mut second = start(&["--resume"]);
    second.wait_for("draft-base-text");
    second.send(b"again-");
    second.wait_for("draft-again-base-text");
    second.kill_display();
    let deadline = Instant::now() + TIMEOUT;
    while !String::from_utf8_lossy(&status().stdout).contains("detached") {
        assert!(
            Instant::now() < deadline,
            "owner did not survive client loss"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let mut third = start(&["--resume"]);
    third.wait_for("draft-again-base-text");
    third.send(b"\x13");
    let deadline = Instant::now() + TIMEOUT;
    while fs::read_to_string(&path).unwrap() != "draft-again-base-text\n" {
        assert!(Instant::now() < deadline, "{}", third.contents());
        thread::sleep(Duration::from_millis(50));
    }
    third.quit();
    assert!(third.wait_exit());
    assert!(!status().status.success());
}

#[cfg(any(target_os = "linux", windows))]
#[test]
#[ignore = "reconnects a multi-workspace owner after a routed launch"]
fn resident_keeps_the_active_slot_and_refuses_hidden_routing() {
    let project = scratch_dir("resident-original");
    let other = scratch_dir("resident-second");
    let home = scratch_dir("resident-routing");
    fs::write(project.join("first.txt"), "original").unwrap();
    fs::write(other.join("second.txt"), "different").unwrap();
    let mut first = App::start_args(
        &project,
        &home,
        &["--resident", "--session", "First"],
        &[("ROBOTOU_SINGLE_INSTANCE", std::path::Path::new("1"))],
    );
    let route = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_robotou"))
            .current_dir(&other)
            .env("ROBOTOU_HOME", &home)
            .env("ROBOTOU_SINGLE_INSTANCE", "1")
            .env("ROBOTOU_SERVER_DIR", home.join("run"))
            .args(args)
            .output()
            .unwrap()
    };
    first.wait_for("first.txt");
    assert!(route(&["--session", "Second"]).status.success());
    first.wait_for("second.txt");
    first.send(b"\x1b\x04");
    assert!(first.wait_exit());
    assert!(!route(&["--session", "First"]).status.success());
    let status = route(&["--resident-status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("detached · 2 session(s)"));
    let mut second = App::start_args(&other, &home, &["--resume"], &[]);
    second.wait_for("second.txt");
    second.send(b"\x1bq");
    second.wait_for("Close session Second?");
    second.send(b"y");
    second.wait_for("first.txt");
    second.quit();
    assert!(second.wait_exit());
}

#[cfg(any(target_os = "linux", windows))]
#[test]
#[ignore = "starts the instance owner and routes a second launch in a pseudo terminal"]
fn instance_routes_a_new_folder_and_returns_to_the_unsaved_editor() {
    let first = scratch_dir("owner-project");
    let second = scratch_dir("other-project");
    let home = scratch_dir("instance-home");
    fs::write(first.join("here.txt"), "owner-content\n").unwrap();
    fs::write(second.join("elsewhere.txt"), "other-content\n").unwrap();
    let mut owner = App::start_with(&first, &home, "Owner", true, &[]);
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
            .env_remove("ROBOTOU_SINGLE_INSTANCE")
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
    let mut returning = App::start_args(
        &project,
        &home,
        &["collab", "work", ".", "--resume", "--device", "desk"],
        &[],
    );
    returning.wait_for("after-unsaved-shared-original");
    returning.wait_for("Not saved");
    returning.send(b"resume-");
    second.wait_for("after-unsaved-resume-shared-original");
    returning.send(b"\x13");
    second.wait_for("Saved");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "after-unsaved-resume-shared-original\n"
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
    let mut owner = App::start_with(
        &project,
        &home,
        "LiveWork",
        true,
        &[("ROBOTOU_SINGLE_INSTANCE", std::path::Path::new("0"))],
    );
    owner.wait_for("notes.txt");
    owner.send(b"\x1bn");
    owner.wait_for("Search everywhere");
    owner.send(b"notes");
    owner.wait_gone("loading");
    owner.send(b"\r");
    owner.wait_for("original-text");
    owner.send(b"owner-");
    owner.wait_for("owner-original-text");

    let mut peer = App::start_with(
        &project,
        &home,
        "livework",
        false,
        &[("ROBOTOU_SINGLE_INSTANCE", std::path::Path::new("0"))],
    );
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
    let mut owner = App::start_with(
        &project,
        &home,
        "switch",
        true,
        &[("ROBOTOU_SINGLE_INSTANCE", std::path::Path::new("0"))],
    );
    owner.wait_for("alpha.txt");
    for name in ["alpha", "bravo"] {
        owner.send(b"\x1bn");
        owner.wait_for("Search everywhere");
        owner.send(name.as_bytes());
        owner.wait_gone("loading");
        owner.send(b"\r");
        owner.wait_for(&format!("{name}-body"));
    }
    let mut peer = App::start_with(
        &project,
        &home,
        "switch",
        false,
        &[("ROBOTOU_SINGLE_INSTANCE", std::path::Path::new("0"))],
    );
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
    // Alt+4: the terminal. What is typed before the shell reads is kept for it.
    app.send(b"\x1b4");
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
    app.send(b"\x1b4");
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
    // Alt+4: the terminal.
    app.send(b"\x1b4");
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

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts the binary in a pseudo terminal; run explicitly"]
fn sessions_shared_name_reaches_the_local_server() {
    let project = scratch_dir("label-project");
    let home = scratch_dir("label-home");
    fs::write(project.join("ready.txt"), "").unwrap();
    let mut app = App::start(&project, &home, "labels", true);
    app.wait_for("ready.txt");
    app.send(b"\x1b4");
    app.wait_for(" terminal ");
    app.send(b"echo ok > ready-shell.txt\r");
    let deadline = Instant::now() + TIMEOUT;
    while !project.join("ready-shell.txt").is_file() {
        assert!(Instant::now() < deadline, "{}", app.contents());
        thread::sleep(Duration::from_millis(25));
    }
    let server = robotou_server::Place::at(home.join("run"));
    let client = robotou_server::Client::connect(&server).unwrap();
    let rows = client.list().unwrap();
    assert_eq!(rows.len(), 1);
    let name = &rows[0].name;
    app.send(b"\x1b2");
    app.wait_for("● here");
    app.send(b"\x1bOQ");
    app.wait_for("Shared terminal name");
    app.wait_for(name);
    app.send(b"Local build");
    app.send(b"\x13");
    app.wait_gone("Clear name");
    app.wait_for("Local build");
    let updated = client.list().unwrap();
    assert_eq!(updated[0].display_name, "Local build");
    assert_eq!(updated[0].name, *name);
    client.set_session_label(name, "Other client").unwrap();
    app.wait_for("Other client");
    drop(client);
    app.quit();
    assert!(app.wait_exit());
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

#[cfg(target_os = "linux")]
#[test]
#[ignore = "uses two real PTYs for a workspace display and its owner"]
fn project_window_moves_only_the_display_and_keeps_the_draft() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    let project = scratch_dir("window-project");
    let home = scratch_dir("window-home");
    let file = project.join("sample.txt");
    fs::write(&file, "original-content\n").unwrap();
    // Capture the launch arguments and supply the terminal ourselves, without a desktop.
    let launcher = home.join("x-terminal-emulator");
    fs::write(&launcher, "#!/bin/sh\n[ \"$1\" = '-e' ] || exit 1\nprintf '%s\\n' \"$3\" \"$4\" > \"$ROBOTOU_HOME/args\"\n").unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(home.to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut owner = App::start_with(
        &project,
        &home,
        "Alpha",
        true,
        &[("PATH", Path::new(&path)), ("DISPLAY", Path::new(":test"))],
    );
    owner.wait_for("sample.txt");
    owner.send(b"\x1bn");
    owner.wait_for("Search everywhere");
    owner.send(b"sample");
    owner.wait_gone("loading");
    owner.send(b"\r");
    owner.wait_for("original-content");
    owner.send(b"before-");
    owner.wait_for("before-original-content");
    owner.send(b"\x1bi");
    owner.wait_for("Show workspace in a separate window");
    owner.send(b"s");
    let until = Instant::now() + TIMEOUT;
    let args = loop {
        if let Ok(text) = fs::read_to_string(home.join("args")) {
            if text.lines().count() == 2 {
                break text;
            }
        }
        assert!(Instant::now() < until, "{}", owner.contents());
        thread::sleep(Duration::from_millis(20));
    };
    let args: Vec<_> = args.lines().collect();
    assert_eq!(args[0], "--internal-project-window");
    let mut display = App::start_args(&project, &home, &args, &[]);
    display.wait_for("before-original-content");
    owner.wait_for("Press Enter or click");
    owner.send(b"wrong-");
    display.send(b"during-");
    display.wait_for("before-during-original-content");
    display.send(b"\x1bq");
    assert!(display.wait_exit(), "{}", display.contents());
    owner.wait_for("before-during-original-content");
    assert_eq!(fs::read_to_string(&file).unwrap(), "original-content\n");
    owner.send(b"\x13");
    owner.quit();
    assert!(owner.wait_exit());
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        "before-during-original-content\n"
    );
}

#[test]
#[ignore = "requires a real terminal and server"]
fn jx_editor_completes_without_external_tools() {
    let project = scratch_dir("jx-project");
    let home = scratch_dir("jx-home");
    let file = project.join("example.jx");
    fs::write(&file, " // ready-to-edit\n").unwrap();
    let mut app = App::start(&project, &home, "jx-complete", true);
    app.wait_for("example.jx");
    app.send(b"\x1bn");
    app.wait_for("Search everywhere");
    app.send(b"example.jx");
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("ready-to-edit");
    app.send(b"JSON.");
    app.wait_for("stringify");
    app.send(b"str");
    app.wait_for("JSON.str");
    app.send(b"\t");
    app.wait_for("JSON.stringify // ready-to-edit");
    app.send(b"\x13");
    app.quit();
    assert!(app.wait_exit());
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        "JSON.stringify // ready-to-edit\n"
    );
}

#[test]
#[ignore = "requires a real terminal and server"]
fn jx_editor_follows_an_alias_to_an_unopened_module() {
    let project = scratch_dir("jx-alias");
    let home = scratch_dir("jx-alias-home");
    fs::write(project.join("math.jx"), "export fn twice(n) => n+n\n").unwrap();
    fs::write(
        project.join("main.jx"),
        "import { twice as double } from './math'\nprint(double(3))\n",
    )
    .unwrap();
    let mut app = App::start(&project, &home, "jx-alias", true);
    app.wait_for("main.jx");
    app.send(b"\x1bn");
    app.wait_for("Search everywhere");
    app.send(b"main.jx");
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("print(double(3))");
    app.send(b"\x1b[B\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C");
    app.send(b"\x02");
    app.wait_for("export fn twice(n)");
    app.quit();
    assert!(app.wait_exit());
}
