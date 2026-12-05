//! The M7.1 gate through the real UI: connect to a real host with `ssh connect`, see the
//! connection and its capabilities on the status line, then `ssh disconnect`. It needs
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
    app.send(b"\x1ba");
    app.send(format!("ssh connect {host}").as_bytes());
    app.send(b"\r");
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

/// The M7.2 gate through the real UI: open a profile's root on the host as the workspace,
/// open a file from go-to-file (fetched over SFTP), edit and save it and find the change on the
/// host; then a change made on the host meanwhile stops a save, and a save that fails (the
/// directory made read-only) keeps the text and is sent by `remote push` once it can be. The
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
        app.send(b"\x1ba");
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
    app.wait_for("Search everywhere");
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

/// The local `ssh` clients of the remote terminal for `session`: the command lines that start
/// with `ssh` and ask for a terminal. On a loopback host the tmux processes on the host side run
/// here too; they start with `tmux` or a shell, so they are not counted.
fn terminal_clients(session: &str) -> Vec<u32> {
    let out = std::process::Command::new("pgrep")
        .args(["-f", &format!("^ssh .*-tt .*{session}")])
        .output()
        .expect("run pgrep");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// The M7.3 gate through the real UI: a command started in the remote terminal keeps running
/// while the connection is lost, and the terminal reattaches to the same tmux session by itself,
/// without a second session, pane or client. The connection is lost by killing the local `ssh`
/// client, as a dropped network would end it. The host root is
/// `~/robotou-remote-test/m7-3-gate` and the tmux session `robotou-m73gate`, both made and
/// removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host with tmux"]
fn a_remote_command_survives_a_lost_connection_and_the_terminal_reattaches() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let session = "robotou-m73gate";
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home_on_host}/robotou-remote-test/m7-3-gate");
    on_host(
        &host,
        &format!("tmux kill-session -t {session} 2>/dev/null; rm -rf '{root}'; mkdir -p '{root}'"),
    );
    let ticks = |host: &str| -> u64 {
        on_host(host, &format!("cat '{root}/ticks' 2>/dev/null || echo 0"))
            .trim()
            .parse()
            .unwrap_or(0)
    };

    let project = scratch_dir("ssh-m73-project");
    let home = scratch_dir("ssh-m73-home");
    fs::write(project.join("local.txt"), "").unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config").join("config.toml"),
        format!(
            "[[remote.hosts]]\nid = \"m73gate\"\ndestination = \"{host}\"\nroot = \"{root}\"\n"
        ),
    )
    .unwrap();
    let name = format!("pty-ssh-m73-{}", std::process::id());
    let command = |app: &mut App, line: &str| {
        app.send(b"\x1ba");
        app.send(line.as_bytes());
        app.send(b"\r");
    };

    let mut app = App::start(&project, &home, &name, true);
    app.wait_for("local.txt");
    command(&mut app, "remote open m73gate");
    app.wait_for("m7-3-gate");
    command(&mut app, "remote terminal");
    app.wait_for("m73gate (remote)");
    // The shell in tmux starts in the workspace root.
    app.wait_for("m7-3-gate$");
    app.send(b"i=0; while :; do i=$((i+1)); echo $i > ticks; echo tick-$i; sleep 0.3; done\r");
    app.wait_for("tick-3");
    let clients_before = terminal_clients(session);

    // Lose the connection.
    for pid in &clients_before {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    app.wait_for("connection lost");
    let at_loss = ticks(&host);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let while_away = ticks(&host);

    // The terminal reattaches by itself and shows the same loop still counting.
    let after = ticks(&host) + 3;
    app.wait_for(&format!("tick-{after}"));
    let clients_after = terminal_clients(session);
    let sessions = on_host(
        &host,
        &format!("tmux list-sessions -F '#S' | grep -cx {session}"),
    );
    let panes = on_host(&host, &format!("tmux list-panes -t {session} | wc -l"));
    let (a, b) = (ticks(&host), {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        ticks(&host)
    });

    // In tmux, Esc belongs to the program, and the hint line says so; Alt+F12 leaves the
    // terminal panel. Stop the loop, go back to local; tmux keeps the session on the host.
    app.wait_for("Esc goes to the program");
    app.send(b"\x03");
    app.send(b"\x1b[24;3~");
    app.wait_gone("Esc goes to the program");
    command(&mut app, "remote close");
    app.wait_for("local.txt");
    let kept = on_host(
        &host,
        &format!("tmux has-session -t {session} && echo kept || echo gone"),
    );
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    let clients_at_end = terminal_clients(session);
    on_host(
        &host,
        &format!("tmux kill-session -t {session} 2>/dev/null; rm -rf '{root}'"),
    );
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);

    eprintln!(
        "ticks: at loss {at_loss}, 1.5 s later {while_away}; after reattach {a} -> {b} in 1.5 s; \
         clients {clients_before:?} -> {clients_after:?}"
    );
    assert_eq!(clients_before.len(), 1, "one ssh client for the terminal");
    assert!(
        while_away > at_loss,
        "the command kept running while disconnected"
    );
    assert_eq!(
        clients_after.len(),
        1,
        "one client after reattaching, not two"
    );
    assert_ne!(
        clients_after, clients_before,
        "a new client, since the old one was killed"
    );
    assert_eq!(
        sessions.trim(),
        "1",
        "the same tmux session, not a second one"
    );
    assert_eq!(
        panes.trim(),
        "1",
        "one pane: the command was not started twice"
    );
    // One loop counts about 5 in 1.5 s; two would count about 10.
    assert!((3..=7).contains(&(b - a)), "one loop running: {a} -> {b}");
    assert_eq!(
        kept.trim(),
        "kept",
        "closing the workspace leaves tmux running on the host"
    );
    assert!(
        clients_at_end.is_empty(),
        "no ssh client left after quitting"
    );
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}

/// Remote git through the real UI: the git panel of a remote workspace shows the repository on
/// the host (its log and changes), and a changed file is marked in the files tree. The host
/// root is `~/robotou-remote-test/m7-4-git`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host with git"]
fn the_git_panel_shows_the_hosts_repository() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home_on_host}/robotou-remote-test/m7-4-git");
    on_host(
        &host,
        &format!(
            "rm -rf '{root}' && mkdir -p '{root}' && cd '{root}' && git init -q && \
             git -c user.name=t -c user.email=t@t.invalid commit -q --allow-empty -m 'host-commit-c41' && \
             printf 'x\\n' > host-change.txt"
        ),
    );
    let project = scratch_dir("ssh-git-project");
    let home = scratch_dir("ssh-git-home");
    fs::write(project.join("local.txt"), "").unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config").join("config.toml"),
        format!(
            "[[remote.hosts]]\nid = \"gitgate\"\ndestination = \"{host}\"\nroot = \"{root}\"\n"
        ),
    )
    .unwrap();
    let session = format!("pty-ssh-git-{}", std::process::id());
    let command = |app: &mut App, line: &str| {
        app.send(b"\x1ba");
        app.send(line.as_bytes());
        app.send(b"\r");
    };

    let mut app = App::start(&project, &home, &session, true);
    app.wait_for("local.txt");
    command(&mut app, "remote open gitgate");
    app.wait_for("host-change.txt");
    let head = on_host(
        &host,
        &format!("cd '{root}' && git rev-parse --short=7 HEAD"),
    );
    command(&mut app, "git");
    app.wait_for(&format!("{} [HEAD]", head.trim()));
    app.wait_for("1 changes");
    let shown = app.contents();
    command(&mut app, "remote close");
    app.wait_for("local.txt");
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    on_host(&host, &format!("rm -rf '{root}'"));
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(shown.contains(head.trim()), "the host's log is shown");
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}

/// Tasks on the host through the real UI: in a remote workspace `term run cargo test` runs on the
/// host, in the project root, under the login shell (where `~/.cargo/bin` is on the PATH, unlike
/// a plain `ssh host cmd`). The project is `~/robotou-remote-test/m7-4-run`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host with tmux and cargo"]
fn run_builds_and_tests_on_the_host() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home_on_host}/robotou-remote-test/m7-4-run");
    let session = "robotou-m74run";
    on_host(
        &host,
        &format!(
            "tmux kill-session -t {session} 2>/dev/null; rm -rf '{root}' && \
             mkdir -p '{home_on_host}/robotou-remote-test' && \
             \"$HOME/.cargo/bin/cargo\" new -q --vcs none '{root}'"
        ),
    );
    let project = scratch_dir("ssh-run-project");
    let home = scratch_dir("ssh-run-home");
    fs::write(project.join("local.txt"), "").unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config").join("config.toml"),
        format!("[[remote.hosts]]\nid = \"m74run\"\ndestination = \"{host}\"\nroot = \"{root}\"\n"),
    )
    .unwrap();
    let name = format!("pty-ssh-run-{}", std::process::id());
    let command = |app: &mut App, line: &str| {
        app.send(b"\x1ba");
        app.send(line.as_bytes());
        app.send(b"\r");
    };

    let mut app = App::start(&project, &home, &name, true);
    app.wait_for("local.txt");
    command(&mut app, "remote open m74run");
    app.wait_for("Cargo.toml");
    command(
        &mut app,
        "term run cargo test -q > test.log 2>&1; echo $? > test.code",
    );
    let start = std::time::Instant::now();
    let code = loop {
        let code = on_host(
            &host,
            &format!("cat '{root}/test.code' 2>/dev/null || true"),
        );
        if !code.trim().is_empty() {
            break code;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(180),
            "cargo test never finished on the host:\n{}",
            app.contents()
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
    };
    let log = on_host(&host, &format!("cat '{root}/test.log'"));
    app.send(b"\x1b[24;3~");
    command(&mut app, "remote close");
    app.wait_for("local.txt");
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    on_host(
        &host,
        &format!("tmux kill-session -t {session} 2>/dev/null; rm -rf '{root}'"),
    );
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert_eq!(code.trim(), "0", "cargo test failed on the host:\n{log}");
    assert!(log.contains("test result: ok"), "{log}");
    assert!(
        !project.join("test.log").exists(),
        "nothing ran in the local project"
    );
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}

/// Two robotous open one host at two folders: each one's terminal is its own, in its own folder,
/// never the other's (they used to share the tmux session `robotou-<profile>`). The folders are
/// `~/robotou-remote-test/two-terms-{a,b}`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host with tmux"]
fn two_workspaces_on_one_host_have_terminals_of_their_own() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let base = format!("{home_on_host}/robotou-remote-test");
    let roots = [format!("{base}/two-terms-a"), format!("{base}/two-terms-b")];
    on_host(
        &host,
        &format!(
            "rm -rf '{0}' '{1}' && mkdir -p '{0}' '{1}' && touch '{0}/a.txt' '{1}/b.txt'",
            roots[0], roots[1]
        ),
    );
    let home = scratch_dir("ssh-two-terms-home");
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config").join("config.toml"),
        format!(
            "[[remote.hosts]]\nid = \"twoterms\"\ndestination = \"{host}\"\nroot = \"{base}\"\n"
        ),
    )
    .unwrap();
    let command = |app: &mut App, line: &str| {
        app.send(b"\x1ba");
        app.send(line.as_bytes());
        app.send(b"\r");
    };
    let mut apps = Vec::new();
    let mut projects = Vec::new();
    for (i, (root, file)) in roots.iter().zip(["a.txt", "b.txt"]).enumerate() {
        let project = scratch_dir(&format!("ssh-two-terms-project-{i}"));
        fs::write(project.join("local.txt"), "").unwrap();
        let name = format!("pty-ssh-two-terms-{i}-{}", std::process::id());
        let mut app = App::start(&project, &home, &name, true);
        app.wait_for("local.txt");
        command(&mut app, &format!("remote open twoterms {root}"));
        app.wait_for(file);
        apps.push(app);
        projects.push(project);
    }
    // Both are open at once; each writes where its own shell is.
    for app in &mut apps {
        command(app, "term run pwd > here.txt");
    }
    let start = std::time::Instant::now();
    let read = |root: &str| on_host(&host, &format!("cat '{root}/here.txt' 2>/dev/null || true"));
    while roots.iter().any(|root| read(root).trim().is_empty()) {
        if start.elapsed() > std::time::Duration::from_secs(30) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let here: Vec<String> = roots.iter().map(|root| read(root)).collect();
    let sessions = on_host(
        &host,
        "tmux list-sessions -F '#{session_name}' 2>/dev/null | grep '^robotou-twoterms' || true",
    );
    let mut screens = Vec::new();
    for mut app in apps {
        app.send(b"\x1b[24;3~");
        app.send(b"\x1bq");
        app.wait_exit();
        screens.push(app.contents());
    }
    let left = on_host(
        &host,
        "tmux list-sessions -F '#{session_name}' 2>/dev/null | grep '^robotou-twoterms' || true",
    );
    on_host(&host, &format!("rm -rf '{}' '{}'", roots[0], roots[1]));
    for project in projects {
        let _ = fs::remove_dir_all(project);
    }
    let _ = fs::remove_dir_all(&home);
    for (root, here) in roots.iter().zip(&here) {
        assert_eq!(
            here.trim(),
            root,
            "each shell is in its own folder\n{screens:#?}"
        );
    }
    assert_eq!(sessions.lines().count(), 2, "two tmux sessions: {sessions}");
    assert!(left.trim().is_empty(), "quit ends them: {left}");
}

/// The Sessions tab on a real host: a terminal opened on the host is listed as shown here, and
/// `x` then `y` ends it there. The folder is `~/robotou-remote-test/sessions-tab`, made and
/// removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host with tmux"]
fn the_sessions_tab_shows_and_ends_a_terminal_on_the_host() {
    let host =
        std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST to run this test");
    let home_on_host = on_host(&host, "printf %s \"$HOME\"");
    let base = format!("{home_on_host}/robotou-remote-test");
    let root = format!("{base}/sessions-tab");
    on_host(
        &host,
        &format!("rm -rf '{root}' && mkdir -p '{root}' && touch '{root}/tab.txt'"),
    );
    let project = scratch_dir("ssh-sessions-tab-project");
    let home = scratch_dir("ssh-sessions-tab-home");
    fs::write(project.join("local.txt"), "").unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config").join("config.toml"),
        format!(
            "[[remote.hosts]]\nid = \"sesstab\"\ndestination = \"{host}\"\nroot = \"{base}\"\n"
        ),
    )
    .unwrap();
    let command = |app: &mut App, line: &str| {
        app.send(b"\x1ba");
        app.send(line.as_bytes());
        app.send(b"\r");
    };
    let ours = || {
        on_host(
            &host,
            "tmux list-sessions -F '#{session_name}' 2>/dev/null | grep '^robotou-sesstab' || true",
        )
    };
    let name = format!("pty-ssh-sessions-tab-{}", std::process::id());
    let mut app = App::start(&project, &home, &name, true);
    app.wait_for("local.txt");
    command(&mut app, &format!("remote open sesstab {root}"));
    app.wait_for("tab.txt");
    command(&mut app, "remote terminal");
    let start = std::time::Instant::now();
    while ours().trim().is_empty() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "the terminal never started on the host:\n{}",
            app.contents()
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let session = ours().trim().to_string();
    app.send(b"\x1b[24;3~");
    command(&mut app, "sessions");
    app.wait_for("● here");
    let listed = app.contents();
    app.send(b"x");
    app.wait_for("y ends it");
    let asked = app.contents();
    app.send(b"y");
    let start = std::time::Instant::now();
    while !ours().trim().is_empty() && start.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let left = ours();
    app.send(b"\x1bq");
    let succeeded = app.wait_exit();
    let screen = app.contents();
    drop(app);
    on_host(&host, &format!("rm -rf '{root}'"));
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&home);
    assert!(listed.contains("● here"), "listed as shown here:\n{listed}");
    // The tab is narrow here: the question names the session on a line of its own.
    let cut = &session[..session.len().min(30)];
    assert!(asked.contains(cut), "{session} asked about:\n{asked}");
    assert!(left.trim().is_empty(), "x, y ends it on the host: {left}");
    assert!(succeeded, "robotou exited with an error:\n{screen}");
}
