//! The remote gates through the real UI, against a real host. They need `ROBOTOU_TEST_SSH_HOST`,
//! a destination with non-interactive key login that is already in `known_hosts`, so they are
//! not run in CI:
//!
//! `ROBOTOU_TEST_SSH_HOST=user@host cargo test -p robotou --test pty_ssh -- --ignored`
//!
//! The M8 gate installs robotou's server on the host from the UI and removes it at the end, so
//! the host must not have one installed by robotou (`~/.robotou/bin/robotou`) when it starts.

mod common;

use std::fs;
use std::time::{Duration, Instant};

use common::{scratch_dir, App};

fn host() -> String {
    std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test")
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host"]
fn connect_and_disconnect_a_real_host_from_the_ui() {
    let host = host();
    let project = scratch_dir("ssh-project");
    let home = scratch_dir("ssh-home");
    fs::write(project.join("local.txt"), "").unwrap();
    let session = format!("pty-ssh-{}", std::process::id());

    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("local.txt");
    app.send(b"\x1ba");
    app.send(format!("ssh connect {host}").as_bytes());
    app.send(b"\r");
    // With or without robotou's server on the host, the login worked.
    app.wait_for(&format!("SSH {host}: connected"));
    let connected = app.contents();

    app.send(b"\x1ba");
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

/// Waits up to `limit` for `done`, failing with `what` and the screen.
fn wait_until(app: &App, what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < limit,
            "{what} within {limit:?}:\n{}",
            app.contents()
        );
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// The local `ssh` clients carrying a host's server connection (`… robotou server stdio`).
fn server_connections(host: &str) -> Vec<u32> {
    let out = std::process::Command::new("pgrep")
        .args(["-f", &format!("^ssh .*{host}.*server stdio")])
        .output()
        .expect("run pgrep");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// The M8 gate through the real UI, in order, since every step uses the host's one server:
///
/// 1. connecting to a host without robotou's server says so; `remote server install` (asked
///    twice) downloads the nightly, puts it in `~/.robotou/bin` and reconnects through it;
/// 2. a workspace on the host: its files tree follows a file made on the host, with no refresh;
/// 3. a file opened from go-to-file is edited and saved to the host; a change made on the host
///    meanwhile stops a save; a save that fails keeps the text, and `remote push` sends it; then
///    a change made on the host shows in the open file by itself, with git's change mark;
/// 4. the git panel shows the host's repository;
/// 5. a loop in the remote terminal keeps running while the connection is lost (its `ssh`
///    killed), and the terminal shows the same session again, not a second one;
/// 6. `term run` runs in the workspace root on the host;
/// 7. the Sessions tab lists the terminal as shown here and ends it after asking;
/// 8. `remote server remove` (asked twice) takes the server off the host again.
///
/// The folder is `~/robotou-remote-test/m8-gate`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host without robotou's server"]
fn the_m8_gate_on_a_real_host() {
    let host = host();
    let installed = on_host(&host, "test -e ~/.robotou && echo yes || echo no");
    assert_eq!(
        installed.trim(),
        "no",
        "{host} already has ~/.robotou: this gate installs and removes it itself"
    );
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home_on_host}/robotou-remote-test/m8-gate");
    let file = format!("{root}/src/on-host.txt");
    let bin = format!("{home_on_host}/.robotou/bin/robotou");
    on_host(
        &host,
        &format!(
            "chmod -R u+w '{root}' 2>/dev/null; rm -rf '{root}' && mkdir -p '{root}/src' && \
             cd '{root}' && git init -q && printf 'remote-marker-7f3\\n' > '{file}' && \
             git add -A && git -c user.name=t -c user.email=t@t.invalid commit -q -m 'host-commit-c41'"
        ),
    );
    let ours = |host: &str| -> Vec<String> {
        on_host(host, &format!("'{bin}' server list 2>/dev/null || true"))
            .lines()
            .filter_map(|l| l.split('\t').nth(3))
            .filter(|name| name.starts_with("robotou-m8gate"))
            .map(str::to_string)
            .collect()
    };

    let project = scratch_dir("ssh-m8-project");
    let home = scratch_dir("ssh-m8-home");
    fs::write(project.join("local.txt"), "").unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config").join("config.toml"),
        format!("[[remote.hosts]]\nid = \"m8gate\"\ndestination = \"{host}\"\nroot = \"{root}\"\n"),
    )
    .unwrap();
    // The sample plugin (M9), run here by python3.
    let sample =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/todos");
    let plugin = home.join("config").join("plugins").join("todos");
    fs::create_dir_all(&plugin).unwrap();
    for file in ["plugin.toml", "todos.py"] {
        fs::copy(sample.join(file), plugin.join(file)).unwrap();
    }
    let name = format!("pty-ssh-m8-{}", std::process::id());
    let command = |app: &mut App, line: &str| {
        app.send(b"\x1ba");
        app.send(line.as_bytes());
        app.send(b"\r");
    };
    let mut app = App::start(&project, &home, &name, true);
    app.wait_for("local.txt");

    // 1. No server: said so; install it.
    command(&mut app, &format!("ssh connect {host}"));
    app.wait_for("no robotou server");
    command(&mut app, "remote server install");
    app.wait_for("it again to confirm");
    command(&mut app, "remote server install");
    app.wait_for_within("robotou server · git", Duration::from_secs(300));
    let after_install = on_host(&host, &format!("'{bin}' --version"));

    // 2. A workspace on the host; the tree follows the host.
    command(&mut app, "remote open m8gate");
    app.wait_for("m8-gate");
    app.wait_gone("local.txt");
    app.wait_for("src");
    on_host(&host, &format!("touch '{root}/made-on-host.txt'"));
    app.wait_for("made-on-host.txt");

    // 3. Open, edit, save; a change on the host stops a save; a failed save is kept and pushed.
    app.send(b"\x1bn");
    app.wait_for("Search everywhere");
    app.send(b"on-host.txt");
    app.wait_gone("loading");
    app.send(b"\r");
    app.wait_for("remote-marker-7f3");
    app.send(b"saved-");
    app.wait_for("saved-remote-marker-7f3");
    app.send(b"\x13");
    app.wait_for("saved to the host: src/on-host.txt");
    let after_save = on_host(&host, &format!("cat '{file}'"));
    on_host(&host, &format!("printf 'changed-on-host\\n' > '{file}'"));
    app.send(b"x");
    app.send(b"\x13");
    app.wait_for("NOT saved to the host");
    let after_conflict = on_host(&host, &format!("cat '{file}'"));
    command(&mut app, "remote revert");
    app.wait_for("took the host's file");
    app.wait_for("changed-on-host");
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
    // Nothing unsaved: a change made on the host shows in the open file by itself.
    on_host(
        &host,
        &format!("printf 'followed-from-host-5e1\\n' > '{file}'"),
    );
    app.wait_for("followed-from-host-5e1");
    // It differs from the host's last commit: its line gets a change mark from git there.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !app
        .contents()
        .lines()
        .any(|l| l.contains("▎") && l.contains("followed-from-host-5e1"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "no change mark beside the changed line:\n{}",
            app.contents()
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    // 4. The git panel shows the host's repository.
    let head = on_host(
        &host,
        &format!("cd '{root}' && git rev-parse --short=7 HEAD"),
    );
    command(&mut app, "git");
    app.wait_for(&format!("{} [HEAD]", head.trim()));

    // 5. A loop in the remote terminal survives a lost connection.
    let ticks = |host: &str| -> u64 {
        on_host(host, &format!("cat '{root}/ticks' 2>/dev/null || echo 0"))
            .trim()
            .parse()
            .unwrap_or(0)
    };
    command(&mut app, "remote terminal");
    app.wait_for("m8gate (remote)");
    app.wait_for("m8-gate$");
    app.send(b"i=0; while :; do i=$((i+1)); echo $i > ticks; echo tick-$i; sleep 0.3; done\r");
    app.wait_for("tick-3");
    let sessions_before = ours(&host);
    let connections = server_connections(&host);
    for pid in &connections {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    let at_loss = ticks(&host);
    std::thread::sleep(Duration::from_millis(1500));
    let while_away = ticks(&host);
    let after = ticks(&host) + 3;
    app.wait_for(&format!("tick-{after}"));
    let sessions_after = ours(&host);
    let (a, b) = (ticks(&host), {
        std::thread::sleep(Duration::from_millis(1500));
        ticks(&host)
    });
    app.send(b"\x03");

    // 6. `term run` runs in the root on the host.
    command(&mut app, "term run pwd > here.txt");
    wait_until(
        &app,
        "term run never wrote here.txt",
        Duration::from_secs(20),
        || {
            !on_host(&host, &format!("cat '{root}/here.txt' 2>/dev/null || true"))
                .trim()
                .is_empty()
        },
    );
    let here = on_host(&host, &format!("cat '{root}/here.txt'"));
    app.send(b"\x1b[24;3~");

    // 7. The Sessions tab lists the terminal as shown here, and x then y ends it there.
    command(&mut app, "sessions");
    app.wait_for("● here");
    let listed = app.contents();
    app.send(b"x");
    app.wait_for("y ends it");
    app.send(b"y");
    wait_until(
        &app,
        "the Sessions tab never ended the terminal",
        Duration::from_secs(20),
        || ours(&host).is_empty(),
    );

    // 7b. The sample plugin, running here, finds a TODO in the host's files through the server.
    on_host(
        &host,
        &format!("printf '// TODO: host-todo-9b4\\n' > '{root}/src/todo.rs'"),
    );
    command(&mut app, "plugin enable todos");
    app.wait_for("plugin enable todos runs");
    command(&mut app, "plugin enable todos");
    app.wait_for("plugin todos enabled");
    command(&mut app, "todos list");
    // Its page: what it found on the host (the line is cut at the pane's edge).
    app.wait_for("src/todo.rs:1: // TODO");

    // 8. Take the server off the host again.
    command(&mut app, "remote close");
    app.wait_for("local.txt");
    command(&mut app, "remote server remove");
    app.wait_for("it again to confirm");
    command(&mut app, "remote server remove");
    wait_until(
        &app,
        "remote server remove never removed it",
        Duration::from_secs(60),
        || on_host(&host, "test -e ~/.robotou && echo yes || echo no").trim() == "no",
    );
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    on_host(&host, &format!("chmod -R u+w '{root}' && rm -rf '{root}'"));
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);

    eprintln!(
        "installed: {}; ticks: at loss {at_loss}, 1.5 s later {while_away}; after {a} -> {b}; \
         sessions {sessions_before:?} -> {sessions_after:?}; connections killed {connections:?}",
        after_install.trim()
    );
    assert!(after_install.contains("robotou"), "{after_install}");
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
    assert_eq!(connections.len(), 1, "one connection to the host's server");
    assert!(
        while_away > at_loss,
        "the loop kept running while disconnected"
    );
    assert_eq!(sessions_before.len(), 1, "{sessions_before:?}");
    assert_eq!(
        sessions_after, sessions_before,
        "the same session, not a second one"
    );
    // One loop counts about 5 in 1.5 s; two would count about 10.
    assert!((3..=7).contains(&(b - a)), "one loop running: {a} -> {b}");
    assert_eq!(here.trim(), root, "term run ran in the root");
    assert!(listed.contains("● here"), "listed as shown here:\n{listed}");
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}
