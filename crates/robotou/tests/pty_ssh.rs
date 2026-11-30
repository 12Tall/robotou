//! The M7.1 gate through the real UI: connect to a real host with `/ssh connect`, see the
//! connection and its capabilities on the status line, then `/ssh disconnect`. It needs
//! `ROBOTOU_TEST_SSH_HOST`, a destination with non-interactive key login that is already in
//! `known_hosts`, so it is not run in CI:
//!
//! `ROBOTOU_TEST_SSH_HOST=user@host cargo test -p robotou --test pty_ssh -- --ignored`

mod common;

use std::fs;

use common::{scratch_dir, App};

#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host"]
fn connect_and_disconnect_a_real_host_from_the_ui() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let project = scratch_dir("ssh-project");
    let home = scratch_dir("ssh-home");
    fs::write(project.join("local.txt"), "").unwrap();
    let session = format!("pty-ssh-{}", std::process::id());

    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("local.txt");
    app.send(b"\x1b");
    app.send(b"/");
    app.send(format!("ssh connect {host}").as_bytes());
    app.send(b"\r");
    app.wait_for(&format!("SSH {host}: connected"));
    let connected = app.contents();

    app.send(b"\x1b");
    app.send(b"/");
    app.send(b"ssh disconnect");
    app.send(b"\r");
    app.wait_for(&format!("SSH {host}: disconnected"));
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    let status = connected
        .lines()
        .find(|l| l.contains("SSH "))
        .unwrap_or_default()
        .trim()
        .to_string();
    eprintln!("status line: {status}");
    assert_eq!(
        status.matches("SSH ").count(),
        1,
        "the connection shows once: {status}"
    );
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}

/// Runs `command` on `host` with the system `ssh`, non-interactively, and returns its output.
fn on_host(host: &str, command: &str) -> String {
    let out = std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-T", "--", host, command])
        .output()
        .expect("run ssh");
    assert!(
        out.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The M7.2 gate through the real UI: open a profile's root on the host as the workspace,
/// open a file from go-to-file (fetched over SFTP), edit and save it and find the change on the
/// host; then a change made on the host meanwhile stops a save, and a save that fails (the
/// directory made read-only) keeps the text and is sent by `/remote push` once it can be. The
/// host root is `~/robotou-remote-test/m7-2-gate`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host"]
fn edit_and_save_a_remote_file_from_the_ui() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home_on_host}/robotou-remote-test/m7-2-gate");
    let file = format!("{root}/src/on-host.txt");
    on_host(
        &host,
        &format!(
            "chmod -R u+w '{root}' 2>/dev/null; rm -rf '{root}' && mkdir -p '{root}/src' && printf 'remote-marker-7f3\n' > '{file}'"
        ),
    );

    let project = scratch_dir("ssh-ws-project");
    let home = scratch_dir("ssh-ws-home");
    fs::write(project.join("local.txt"), "").unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config").join("config.toml"),
        format!("[[remote.hosts]]\nid = \"gate\"\ndestination = \"{host}\"\nroot = \"{root}\"\n"),
    )
    .unwrap();
    let session = format!("pty-ssh-ws-{}", std::process::id());
    let command = |app: &mut App, line: &str| {
        app.send(b"\x1b");
        app.send(b"/");
        app.send(line.as_bytes());
        app.send(b"\r");
    };

    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("local.txt");
    command(&mut app, "remote open gate");
    app.wait_for("m7-2-gate");
    app.wait_gone("local.txt");

    // Open from go-to-file, edit, save: the host has it.
    app.send(b"\x1bn");
    app.wait_for("Go to file");
    app.send(b"on-host");
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("remote-marker-7f3");
    app.send(b"saved-");
    app.wait_for("saved-remote-marker-7f3");
    app.send(b"\x13");
    app.wait_for("saved to the host: src/on-host.txt");
    let after_save = on_host(&host, &format!("cat '{file}'"));

    // Someone changes the file on the host; saving again is refused and nothing is overwritten.
    on_host(&host, &format!("printf 'changed-on-host\n' > '{file}'"));
    app.send(b"x");
    app.send(b"\x13");
    app.wait_for("NOT saved to the host");
    let after_conflict = on_host(&host, &format!("cat '{file}'"));
    command(&mut app, "remote revert");
    app.wait_for("took the host's file");
    app.wait_for("changed-on-host");

    // A save that fails on the host (its directory read-only) keeps the text here.
    on_host(&host, &format!("chmod a-w '{root}/src'"));
    app.send(b"offline-");
    app.send(b"\x13");
    app.wait_for("NOT saved to the host");
    app.wait_for("1 not on host");
    let after_failure = on_host(&host, &format!("cat '{file}'"));
    on_host(&host, &format!("chmod u+w '{root}/src'"));
    command(&mut app, "remote push");
    app.wait_for("saved to the host: src/on-host.txt");
    app.wait_gone("1 not on host");
    let after_push = on_host(&host, &format!("cat '{file}'"));

    command(&mut app, "remote close");
    app.wait_for("local.txt");
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    on_host(&host, &format!("chmod -R u+w '{root}' && rm -r '{root}'"));
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);

    assert_eq!(
        after_save, "saved-remote-marker-7f3\n",
        "the save reached the host"
    );
    assert_eq!(
        after_conflict, "changed-on-host\n",
        "the host's change was kept"
    );
    assert_eq!(
        after_failure, "changed-on-host\n",
        "a failed save left the host's file alone"
    );
    assert_eq!(
        after_push, "offline-changed-on-host\n",
        "push sent the kept text"
    );
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}
