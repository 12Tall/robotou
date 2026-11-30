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
