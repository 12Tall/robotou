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

/// M7.2 through the real UI: open a profile's root on the host as the workspace, see its tree,
/// open a file from go-to-file (fetched over SFTP), check it is read-only, and close back to the
/// local project. The host root is `~/robotou-remote-test/m7-2-open`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host"]
fn open_a_remote_workspace_and_a_file_from_the_ui() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home_on_host}/robotou-remote-test/m7-2-open");
    on_host(
        &host,
        &format!(
            "mkdir -p '{root}/src' && printf 'remote-marker-7f3\\n' > '{root}/src/on-host.txt'"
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

    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("local.txt");
    app.send(b"\x1b");
    app.send(b"/");
    app.send(b"remote open gate");
    app.send(b"\r");
    app.wait_for("m7-2-open");
    app.wait_for("src");
    app.wait_gone("local.txt");

    app.send(b"\x1bn");
    app.wait_for("Go to file");
    app.send(b"on-host");
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("remote-marker-7f3");
    app.wait_for("on-host.txt [RO]");
    app.send(b"typed");
    // Typing is refused; give it time to have shown up if it were not.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let opened = app.contents();

    app.send(b"\x1b");
    app.send(b"/");
    app.send(b"remote close");
    app.send(b"\r");
    app.wait_for("local.txt");
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);

    let on_server = on_host(&host, &format!("cat '{root}/src/on-host.txt'"));
    on_host(&host, &format!("rm -r '{root}'"));
    let cached = home
        .join("data")
        .join("remote")
        .join("gate")
        .join(root.trim_start_matches('/'))
        .join("src")
        .join("on-host.txt");
    let cached_text = fs::read_to_string(&cached).unwrap_or_default();
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(
        !opened.contains("typedremote"),
        "a read-only copy took typing"
    );
    assert_eq!(
        on_server, "remote-marker-7f3\n",
        "the host's file is unchanged"
    );
    assert_eq!(
        cached_text, "remote-marker-7f3\n",
        "the copy came from the host"
    );
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}
