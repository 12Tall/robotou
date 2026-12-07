//! One login for the probe and the server, against a fake `ssh` program: a shell script
//! that counts its runs and runs the remote command on this machine, with a home folder of its
//! own. No server is started; the real one is tried by `crates/robotou/tests/server_ssh.rs`.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use robotou_remote::connection::ATTEMPT_TIMEOUT;
use robotou_remote::{login, Connection, ConnectionState, OpenSsh, SshError, SshOptions};

/// One test at a time: a script just written cannot be run while another thread forks with its
/// file still open ("text file busy").
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A fake `ssh`, its home folder, and the file that counts its runs.
struct Fake {
    dir: tempfile::TempDir,
    ssh: OpenSsh,
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl Fake {
    /// `behaviour` is shell run before the remote command, with `$last` the command.
    fn new(behaviour: &str) -> Fake {
        let turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".robotou/bin")).unwrap();
        let program = dir.path().join("ssh");
        let script = format!(
            "#!/bin/sh\necho run >> '{runs}'\nfor last; do :; done\n\
             export HOME='{home}' PATH=/usr/bin:/bin\n{behaviour}\nexec /bin/sh -c \"$last\"\n",
            runs = dir.path().join("runs").display(),
            home = home.display(),
        );
        write_executable(&program, &script);
        let ssh = OpenSsh::new(SshOptions {
            program,
            ..SshOptions::default()
        });
        Fake {
            dir,
            ssh,
            _turn: turn,
        }
    }

    /// A robotou on the host that answers `server status` with `status` and `server stdio` with
    /// `stdio` (shell).
    fn with_server(self, status: i32, stdio: &str) -> Fake {
        let robotou =
            format!("#!/bin/sh\nif [ \"$2\" = status ]; then exit {status}; fi\n{stdio}\n");
        write_executable(&self.home().join(".robotou/bin/robotou"), &robotou);
        self
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// How many times `ssh` ran.
    fn runs(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("runs"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    fn connect(&self) -> Result<login::Found, SshError> {
        login::connect(
            &self.ssh,
            "dev",
            Duration::from_secs(20),
            &AtomicBool::new(false),
        )
    }
}

fn write_executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_host_without_a_server_is_probed_with_one_login() {
    let fake = Fake::new("echo 'Welcome to dev!'");
    let found = fake.connect().unwrap();
    assert!(found.server.is_none());
    assert_eq!(found.caps.os, "Linux");
    assert_eq!(found.caps.home, fake.home().to_str().unwrap());
    assert_eq!(fake.runs(), 1);
}

#[test]
fn a_server_that_has_no_server_stdio_is_found_to_be_old_with_one_login() {
    // What a robotou from before M8 does: prints its usage and ends.
    let fake = Fake::new("").with_server(0, "echo usage >&2; exit 2");
    let found = fake.connect().unwrap();
    assert_eq!(
        found.caps.server.as_deref(),
        fake.home().join(".robotou/bin/robotou").to_str()
    );
    let error = found.server.expect("a server was found").err().unwrap();
    assert!(robotou_server::client::no_greeting(&error), "{error}");
    assert_eq!(fake.runs(), 1);
}

#[test]
fn a_greeting_that_is_not_ours_fails_the_link_after_one_login() {
    // A greeting that is not a frame of ours: the connection fails, and says what it can.
    let fake = Fake::new("").with_server(3, "printf 'not a frame at all, so long'; sleep 1");
    let found = fake.connect().unwrap();
    assert!(found.caps.server.is_some());
    assert!(found.server.expect("a server was found").is_err());
    assert_eq!(fake.runs(), 1);
}

#[test]
fn the_probe_leaves_the_input_for_the_server() {
    // The fake server copies what it is sent after the greeting it cannot give: `head -c` sees
    // the handshake's hello frame, which reaches it whole.
    let out = tempfile::tempdir().unwrap();
    let copy = out.path().join("copy");
    let fake = Fake::new("").with_server(0, &format!("head -c 8 > '{}'", copy.display()));
    let found = fake.connect().unwrap();
    assert!(found.server.expect("a server was found").is_err());
    let got = std::fs::read(&copy).unwrap();
    assert_eq!(got.len(), 8, "{got:?}");
}

#[test]
fn a_refused_login_is_sorted_as_before_and_ends_the_attempt() {
    let fake = Fake::new("echo 'deb@dev: Permission denied (publickey).' >&2; exit 255");
    assert!(matches!(fake.connect(), Err(SshError::AuthRequired(_))));
    drop(fake);
    let fake =
        Fake::new("echo 'ssh: connect to host dev port 22: Connection refused' >&2; exit 255");
    assert!(matches!(fake.connect(), Err(SshError::Unreachable(_))));
}

#[test]
fn a_host_that_does_not_run_the_posix_probe_is_failed_for_the_windows_probe() {
    let fake = Fake::new("echo \"'sh' is not recognized\" >&2; exit 1");
    match fake.connect() {
        Err(SshError::Failed(why)) => assert!(why.contains("not recognized"), "{why}"),
        other => panic!("{:?}", other.map(|f| f.caps)),
    }
    drop(fake);
    // The output of a shell that ends before the end marker is not a report either.
    let fake = Fake::new("echo robotou-probe-begin; echo os=Linux; exit 0");
    let _ = fake.connect().err().expect("cut off");
}

#[test]
fn an_attempt_that_hangs_ends_and_cancel_ends_it_at_once() {
    let fake = Fake::new("sleep 30");
    let start = Instant::now();
    let err = login::connect(
        &fake.ssh,
        "dev",
        Duration::from_millis(300),
        &AtomicBool::new(false),
    )
    .err()
    .unwrap();
    assert_eq!(err, SshError::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(10));

    let cancel = AtomicBool::new(false);
    let start = Instant::now();
    let err = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            cancel.store(true, Ordering::SeqCst);
        });
        login::connect(&fake.ssh, "dev", ATTEMPT_TIMEOUT, &cancel)
            .err()
            .unwrap()
    });
    assert_eq!(err, SshError::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(10));
}

/// Connects as the app does, through `ssh` itself, and waits for the state to settle.
fn settled(fake: &Fake) -> Connection {
    let mut conn =
        Connection::new("dev", std::sync::Arc::new(fake.ssh.clone())).with_ssh(fake.ssh.clone());
    conn.connect();
    let start = Instant::now();
    while conn.state() == &ConnectionState::Connecting {
        assert!(start.elapsed() < Duration::from_secs(30), "no result");
        std::thread::sleep(Duration::from_millis(20));
        conn.poll();
    }
    conn
}

#[test]
fn a_connection_to_an_old_server_settles_on_one_run() {
    let fake = Fake::new("").with_server(0, "exit 2");
    let conn = settled(&fake);
    assert!(
        matches!(conn.state(), ConnectionState::OldServer { protocol: 1, .. }),
        "{:?}",
        conn.state()
    );
    assert_eq!(fake.runs(), 1);
}

#[test]
fn a_connection_to_a_host_without_a_server_settles_on_one_run() {
    let fake = Fake::new("");
    let conn = settled(&fake);
    assert!(matches!(conn.state(), ConnectionState::NoServer(_)));
    assert_eq!(fake.runs(), 1);
}
