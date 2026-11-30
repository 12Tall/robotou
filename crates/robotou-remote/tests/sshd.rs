//! Tests against two throwaway SSH servers started by `ci/sshd/start.sh`, which writes an SSH
//! config for them. They are ignored by default and run in CI's "SSH servers" job:
//!
//! ```sh
//! ci/sshd/start.sh "$DIR"
//! ROBOTOU_TEST_SSHD_CONFIG="$DIR/ssh_config" cargo test -p robotou-remote --test sshd -- --ignored
//! ```
//!
//! Without `ROBOTOU_TEST_SSHD_CONFIG` they fail rather than pass without running.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use robotou_remote::{
    Connection, ConnectionState, OpenSsh, RunOutput, SshError, SshOptions, Transport,
};

fn ssh() -> OpenSsh {
    let config = std::env::var_os("ROBOTOU_TEST_SSHD_CONFIG")
        .expect("set ROBOTOU_TEST_SSHD_CONFIG to the ssh_config ci/sshd/start.sh wrote");
    OpenSsh::new(SshOptions {
        config_file: Some(PathBuf::from(config)),
        ..SshOptions::default()
    })
}

fn settle(conn: &mut Connection) {
    let start = Instant::now();
    while conn.state() == &ConnectionState::Connecting {
        assert!(start.elapsed() < Duration::from_secs(60), "no result");
        conn.poll();
        thread::sleep(Duration::from_millis(10));
    }
}

fn connect(destination: &str) -> Connection {
    let mut conn = Connection::new(destination, Arc::new(ssh()));
    conn.connect();
    settle(&mut conn);
    conn
}

fn hostname(conn: &Connection) -> &str {
    match conn.state() {
        ConnectionState::Connected(caps) => &caps.hostname,
        other => panic!("{}: {other:?}", conn.destination()),
    }
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn each_host_answers_as_itself() {
    // Both at once, so neither connection can borrow the other's result.
    let mut alpha = Connection::new("alpha", Arc::new(ssh()));
    let mut beta = Connection::new("beta", Arc::new(ssh()));
    alpha.connect();
    beta.connect();
    settle(&mut alpha);
    settle(&mut beta);
    assert_eq!(hostname(&alpha), "robotou-alpha");
    assert_eq!(hostname(&beta), "robotou-beta");
    let ConnectionState::Connected(caps) = alpha.state() else {
        unreachable!()
    };
    assert_eq!(caps.home, "/home/robotou");
    assert!(caps.tmux.is_some() && caps.git.is_some(), "{caps:?}");
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_host_with_another_hosts_key_is_refused_and_not_retried() {
    let conn = connect("alpha-claiming-beta");
    assert!(
        matches!(
            conn.state(),
            ConnectionState::AuthRequired(SshError::HostKeyChanged(_))
        ),
        "{:?}",
        conn.state()
    );
    assert_eq!(conn.retry_in(Instant::now()), None);
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn an_unknown_host_key_is_refused() {
    let conn = connect("alpha-unknown");
    assert!(
        matches!(
            conn.state(),
            ConnectionState::AuthRequired(SshError::HostKeyUnknown(_))
        ),
        "{:?}",
        conn.state()
    );
    assert_eq!(conn.retry_in(Instant::now()), None);
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_wrong_user_needs_authentication() {
    let conn = connect("alpha-wrong-user");
    assert!(
        matches!(
            conn.state(),
            ConnectionState::AuthRequired(SshError::AuthRequired(_))
        ),
        "{:?}",
        conn.state()
    );
    assert_eq!(conn.retry_in(Instant::now()), None);
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_closed_port_is_unreachable_and_retried() {
    let mut conn = connect("closed-port");
    assert!(
        matches!(conn.state(), ConnectionState::Unreachable(_)),
        "{:?}",
        conn.state()
    );
    assert!(conn.retry_in(Instant::now()).is_some());
    conn.disconnect();
    assert_eq!(conn.retry_in(Instant::now()), None);
}

/// The real `ssh`, except that it never sees the cancel flag, so a login that was given up on
/// still finishes and its answer still arrives: a stale result.
struct Uncancellable {
    ssh: OpenSsh,
    finished: AtomicUsize,
}

impl Transport for Uncancellable {
    fn run(
        &self,
        destination: &str,
        remote_command: &str,
        timeout: Duration,
        _cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError> {
        let out = self.ssh.run(
            destination,
            remote_command,
            timeout,
            &AtomicBool::new(false),
        );
        self.finished.fetch_add(1, Ordering::SeqCst);
        out
    }
}

fn wait_finished(transport: &Uncancellable, count: usize) {
    let start = Instant::now();
    while transport.finished.load(Ordering::SeqCst) < count {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "ssh never finished"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_successful_login_that_arrives_after_disconnect_is_dropped() {
    let transport = Arc::new(Uncancellable {
        ssh: ssh(),
        finished: AtomicUsize::new(0),
    });
    let mut conn = Connection::new("alpha", transport.clone());
    conn.connect();
    conn.disconnect();
    // The login succeeds on the server, and its answer reaches the connection...
    wait_finished(&transport, 1);
    // ...which ignores it, since it belongs to an attempt that was given up on.
    assert!(!conn.poll());
    assert_eq!(conn.state(), &ConnectionState::Disconnected);

    // A new attempt is applied as usual.
    conn.connect();
    settle(&mut conn);
    assert_eq!(hostname(&conn), "robotou-alpha");
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn sftp_over_ssh_writes_and_reads_a_file_on_the_right_host() {
    let ssh = ssh();
    let mut alpha = robotou_remote::Sftp::spawn(ssh.sftp_command("alpha").unwrap()).unwrap();
    let mut beta = robotou_remote::Sftp::spawn(ssh.sftp_command("beta").unwrap()).unwrap();
    let home = alpha.client().realpath(".").unwrap();
    let path = format!("{home}/robotou-sftp-test.txt");
    alpha
        .client()
        .write_file(&path, b"written on alpha\n", 0o644, false)
        .unwrap();
    assert_eq!(
        alpha.client().read_file(&path, 1024).unwrap(),
        b"written on alpha\n"
    );
    // beta is another machine: the file is not there. (Removed before asserting, so a failure
    // leaves nothing behind.)
    let on_beta = beta.client().stat(&path);
    alpha.client().remove(&path).unwrap();
    assert!(on_beta.unwrap_err().is_not_found());
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn sftp_to_a_host_with_another_hosts_key_is_refused() {
    let command = ssh().sftp_command("alpha-claiming-beta").unwrap();
    let Err(err) = robotou_remote::Sftp::spawn(command) else {
        panic!("sftp started on a host with the wrong key");
    };
    assert!(
        matches!(
            err,
            robotou_remote::SftpError::Ssh(SshError::HostKeyChanged(_))
        ),
        "{err:?}"
    );
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn the_remote_backend_lists_a_project_on_the_host_over_ssh() {
    use robotou_core::workspace_fs::{FileSystemBackend, RelPath};

    let ssh = ssh();
    let mut sftp = robotou_remote::Sftp::spawn(ssh.sftp_command("alpha").unwrap()).unwrap();
    let c = sftp.client();
    let root = format!("{}/robotou-backend-test", c.realpath(".").unwrap());
    let _ = c.mkdir(&root, 0o755);
    let _ = c.mkdir(&format!("{root}/src"), 0o755);
    let _ = c.mkdir(&format!("{root}/target"), 0o755);
    for (file, text) in [
        (".gitignore", "target/\n"),
        ("src/main.rs", "fn main() {}\n"),
        ("target/app", ""),
    ] {
        c.write_file(&format!("{root}/{file}"), text.as_bytes(), 0o644, false)
            .unwrap();
    }

    let backend = robotou_remote::RemoteBackend::over_ssh(ssh, "alpha", &root).unwrap();
    let mut names: Vec<(String, bool)> = backend
        .list_dir(&RelPath::root())
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.is_dir))
        .collect();
    names.sort();
    let mut files: Vec<String> = backend
        .list_files(1000)
        .unwrap()
        .into_iter()
        .map(|p| p.as_str().to_string())
        .collect();
    files.sort();

    for file in [".gitignore", "src/main.rs", "target/app"] {
        c.remove(&format!("{root}/{file}")).unwrap();
    }
    for dir in ["src", "target", ""] {
        c.rmdir(format!("{root}/{dir}").trim_end_matches('/'))
            .unwrap();
    }
    assert_eq!(names, [(".gitignore".into(), false), ("src".into(), true)]);
    assert_eq!(files, [".gitignore", "src/main.rs"]);
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn saving_over_ssh_replaces_the_file_and_refuses_a_change_on_the_host() {
    use robotou_core::workspace_fs::RelPath;
    use robotou_remote::{Base, RemoteFiles, StoreError};

    let ssh = ssh();
    let mut sftp = robotou_remote::Sftp::spawn(ssh.sftp_command("alpha").unwrap()).unwrap();
    let c = sftp.client();
    let root = format!("{}/robotou-store-test", c.realpath(".").unwrap());
    let _ = c.mkdir(&root, 0o755);
    let file = format!("{root}/notes.txt");
    c.write_file(&file, b"first\n", 0o644, false).unwrap();

    let backend = robotou_remote::RemoteBackend::over_ssh(ssh, "alpha", &root).unwrap();
    let rel = RelPath::parse("notes.txt").unwrap();
    let fetched = backend.fetch(&rel, 1024).unwrap();
    let saved = backend.store(&rel, b"second\n", Base::Version(fetched.version));
    let after_save = c.read_file(&file, 1024).unwrap();
    // Someone else writes the file; a save from the old version is refused.
    c.write_file(&file, b"theirs\n", 0o644, false).unwrap();
    let refused = backend.store(&rel, b"mine\n", Base::Version(fetched.version));
    let after_refusal = c.read_file(&file, 1024).unwrap();
    let names: Vec<String> = c
        .read_dir(&root)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();

    c.remove(&file).unwrap();
    c.rmdir(&root).unwrap();
    assert!(saved.is_ok(), "{:?}", saved.err().map(|e| e.to_string()));
    assert_eq!(after_save, b"second\n");
    assert!(matches!(refused, Err(StoreError::Conflict(_))));
    assert_eq!(after_refusal, b"theirs\n");
    assert_eq!(names, ["notes.txt"], "no temporary file is left behind");
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn git_on_the_host_shows_status_and_diffs_stages_and_commits() {
    use robotou_git::GitRepo;

    let ssh = Arc::new(ssh());
    let run = |command: &str| {
        let out = ssh
            .run(
                "alpha",
                command,
                Duration::from_secs(30),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(out.status, Some(0), "{command}: {}", out.stderr);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let home = run("printf %s \"$HOME\"");
    let root = format!("{home}/robotou-git-test");
    run(&format!(
        "rm -rf {root} && mkdir -p {root} && cd {root} && git init -q && \
         git config user.name Robotou && git config user.email robotou@test.invalid && \
         printf 'one\\n' > tracked.txt && git add tracked.txt && git commit -q -m first && \
         printf 'two\\n' >> tracked.txt && printf 'new\\n' > 'new file.txt'"
    ));

    // The local stand-in for the root: the cache root of a remote workspace.
    let local = std::env::temp_dir().join(format!("robotou-git-cache-{}", std::process::id()));
    std::fs::create_dir_all(&local).unwrap();
    let host = Arc::new(robotou_remote::git::SshGit::new(
        ssh.clone(),
        "alpha",
        &local,
        &root,
    ));
    let repo = GitRepo::discover_with(&local, host).expect("a repository on the host");
    assert_eq!(repo.root, local);

    let mut changes: Vec<String> = repo
        .status()
        .unwrap()
        .into_iter()
        .map(|c| c.path.to_string_lossy().into_owned())
        .collect();
    changes.sort();
    let diff = repo.diff_file(&local.join("tracked.txt"), false).unwrap();
    let untracked = repo.diff_file(&local.join("new file.txt"), false).unwrap();
    repo.stage(&[local.join("tracked.txt"), local.join("new file.txt")])
        .unwrap();
    repo.commit("second: it's \"quoted\"").unwrap();
    let log = repo.log(10).unwrap();
    let after = repo.status().unwrap();
    let marks_before = log.len();
    run(&format!("rm -rf {root}"));
    let _ = std::fs::remove_dir_all(&local);

    assert_eq!(changes, ["new file.txt", "tracked.txt"]);
    assert!(diff.contains("+two"), "{diff}");
    assert!(
        untracked.contains("+new"),
        "an untracked file shows as new: {untracked}"
    );
    assert_eq!(marks_before, 2);
    assert_eq!(log[0].subject, "second: it's \"quoted\"");
    assert!(after.is_empty(), "{after:?}");
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_forward_reaches_a_port_on_the_host_through_loopback() {
    use robotou_remote::forward::{Forward, ForwardRule, ForwardState};
    use std::io::Read;

    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // The host's own sshd, as the host sees it.
    let rule = ForwardRule::parse(&format!("{port}:localhost:22")).unwrap();
    let mut forward = Forward::start(ssh(), "alpha", rule).unwrap();
    let start = Instant::now();
    let mut banner = String::new();
    while !banner.starts_with("SSH-2.0") {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "nothing came through the forward: {:?}",
            forward.state()
        );
        forward.poll(Instant::now());
        if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 64];
            if let Ok(n) = stream.read(&mut buf) {
                banner = String::from_utf8_lossy(&buf[..n]).into_owned();
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    // While it runs, it holds the loopback port.
    let held = std::net::TcpListener::bind(("127.0.0.1", port)).is_err();
    forward.stop();
    assert!(matches!(forward.state(), ForwardState::Stopped(_)));
    assert!(held, "the forward holds 127.0.0.1:{port}");
    assert!(
        std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
        "stopping it frees the port"
    );
}
