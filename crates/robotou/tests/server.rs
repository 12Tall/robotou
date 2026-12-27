//! The real binary as the server that keeps terminals: `robotou server attach` in a pseudo
//! terminal, as the terminal pane runs it, starts the server, shows a shell, and leaves it
//! running when it is killed; the next attach shows its screen again. Ignored by default because
//! it starts a detached server process; CI runs it on Linux and Windows with
//! `cargo test -p robotou --test server -- --ignored`.

mod common;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::Read;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};

const TIMEOUT: Duration = Duration::from_secs(30);
const EXE: &str = env!("CARGO_BIN_EXE_robotou");

/// A shell and a line that makes it print `42` without `42` in the line itself.
fn shell_and_sum() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("cmd.exe", "set /a 40+2\r")
    } else {
        ("/bin/sh", "echo $((40+2))\r")
    }
}

/// `robotou server attach <name>` running in a PTY.
struct Attach {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn std::io::Write + Send>,
    output: Receiver<Vec<u8>>,
    seen: Vec<u8>,
    /// Cursor position queries answered so far.
    answered: usize,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Attach {
    fn start(dir: &Path, name: &str) -> Attach {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(EXE);
        cmd.args(["server", "attach", name, "--shell", shell_and_sum().0]);
        cmd.arg("--workspace");
        cmd.arg(owned_root(dir));
        cmd.arg("--cwd");
        cmd.arg(owned_root(dir));
        cmd.arg("--dir");
        cmd.arg(dir);
        let temp = owned_root(dir).join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        cmd.env_remove("ROBOTOU_HOME");
        cmd.env_remove("ROBOTOU_SERVER_DIR");
        cmd.env("ROBOTOU_SERVER_DIR", dir);
        cmd.env("TMPDIR", &temp);
        #[cfg(windows)]
        {
            cmd.env("TEMP", &temp);
            cmd.env("TMP", &temp);
        }
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (tx, output) = channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Attach {
            child,
            writer: pair.master.take_writer().unwrap(),
            output,
            seen: Vec::new(),
            answered: 0,
            _master: pair.master,
        }
    }

    fn send(&mut self, text: &str) {
        self.writer.write_all(text.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    /// Answers the cursor position queries a real terminal would: the Windows console host
    /// sends one at start and waits for it.
    fn answer_queries(&mut self) {
        let queries = self.seen.windows(4).filter(|w| w == b"\x1b[6n").count();
        while self.answered < queries {
            self.answered += 1;
            self.send("\x1b[1;1R");
        }
    }

    fn wait_for(&mut self, needle: &str) {
        let start = Instant::now();
        while !String::from_utf8_lossy(&self.seen).contains(needle) {
            let left = TIMEOUT.saturating_sub(start.elapsed());
            match self.output.recv_timeout(left) {
                Ok(bytes) => {
                    self.seen.extend_from_slice(&bytes);
                    self.answer_queries();
                }
                Err(_) => panic!(
                    "no {needle:?}; saw {:?}",
                    String::from_utf8_lossy(&self.seen)
                ),
            }
        }
    }
}

impl Drop for Attach {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let _ = self.child.kill();
        while Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// `robotou server <args> --dir <dir>`: its exit code and output.
fn owned_root(dir: &Path) -> &Path {
    if dir.file_name().is_some_and(|name| name == "run") {
        dir.parent().unwrap_or(dir)
    } else {
        dir
    }
}

thread_local! {
    static POLL_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn server(dir: &Path, args: &[&str]) -> (i32, String) {
    let deadline = POLL_DEADLINE
        .with(Cell::get)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(10));
    server_until(dir, args, deadline)
}

fn server_until(dir: &Path, args: &[&str], deadline: Instant) -> (i32, String) {
    let temp = owned_root(dir).join("tmp");
    std::fs::create_dir_all(&temp).expect("create command temporary directory");
    let mut command = Command::new(EXE);
    command
        .arg("server")
        .args(args)
        .arg("--dir")
        .arg(dir)
        .env_remove("ROBOTOU_HOME")
        .env_remove("ROBOTOU_SERVER_DIR")
        .env("ROBOTOU_SERVER_DIR", dir)
        .env("TMPDIR", &temp);
    #[cfg(windows)]
    command.env("TEMP", &temp).env("TMP", &temp);
    let out = owned_command_until(dir, &mut command, deadline);
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn owned_command_until(
    dir: &Path,
    command: &mut Command,
    deadline: Instant,
) -> std::process::Output {
    match common::run_command_bounded(command, deadline) {
        common::CommandOutcome::Complete(output) => output,
        common::CommandOutcome::Uncertain => {
            mark_cleanup_uncertain(dir);
            panic!("server command did not finish before its deadline");
        }
    }
}

fn run_isolated_test(dir: &ServerDir, test: &str, marker: &str) {
    let mut command = Command::new(std::env::current_exe().expect("current test executable"));
    command
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env("ROBOTOU_TEST_ISOLATED_CASE", marker)
        .env("ROBOTOU_TEST_ISOLATED_ROOT", dir.as_os_str())
        .env_remove("ROBOTOU_HOME")
        .env_remove("ROBOTOU_SERVER_DIR")
        .env("ROBOTOU_SERVER_DIR", &dir.place)
        .env("TMPDIR", dir.join("tmp"));
    #[cfg(windows)]
    command
        .env("TEMP", dir.join("tmp"))
        .env("TMP", dir.join("tmp"));
    let output = owned_command_until(
        &dir.place,
        &mut command,
        Instant::now() + Duration::from_secs(60),
    );
    assert!(
        output.status.success(),
        "isolated test {test} failed:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn isolated_root(marker: &str) -> Option<PathBuf> {
    (std::env::var("ROBOTOU_TEST_ISOLATED_CASE").ok().as_deref() == Some(marker))
        .then(|| PathBuf::from(std::env::var_os("ROBOTOU_TEST_ISOLATED_ROOT").unwrap()))
}

fn start_server(dir: &Path) {
    let temp = owned_root(dir).join("tmp");
    std::fs::create_dir_all(&temp).expect("create server temporary directory");
    let mut command = Command::new(EXE);
    command
        .args(["server", "run"])
        .arg("--dir")
        .arg(dir)
        .env_remove("ROBOTOU_HOME")
        .env_remove("ROBOTOU_SERVER_DIR")
        .env("ROBOTOU_SERVER_DIR", dir)
        .env("TMPDIR", &temp)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    drop(command.spawn().expect("start owned server command"));
    wait_until("the server did not start", || {
        server(dir, &["status"]).0 == 0
    });
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    POLL_DEADLINE.set(Some(deadline));
    while !ok() {
        if Instant::now() >= deadline {
            POLL_DEADLINE.set(None);
            panic!("{what}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    POLL_DEADLINE.set(None);
}

#[derive(Default)]
struct ServerState {
    cleanup_uncertain: AtomicBool,
}

fn server_registry() -> &'static Mutex<HashMap<PathBuf, Weak<ServerState>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<ServerState>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mark_cleanup_uncertain(path: &Path) {
    let registry = server_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(state) = registry
        .iter()
        .filter(|(root, _)| path.starts_with(root))
        .max_by_key(|(root, _)| root.as_os_str().len())
        .and_then(|(_, state)| state.upgrade())
    {
        state.cleanup_uncertain.store(true, Ordering::SeqCst);
    }
}

/// A short runtime directory that stops its detached server and jobs before removing its files.
struct ServerDir {
    owner: Option<tempfile::TempDir>,
    place: PathBuf,
    jobs: Mutex<Vec<String>>,
    state: Arc<ServerState>,
}

/// `Some(true)` is returned only when every tracked job is confirmed absent or ended with no
/// keeper. Read/parse errors are uncertainty, not completion.
fn tracked_jobs_gone(place: &Path, jobs: &[String]) -> Option<bool> {
    let mut gone = true;
    for id in jobs {
        let path = place.join("jobs").join(id).join("job.json");
        match std::fs::read(path) {
            Ok(bytes) => {
                let job: robotou_server::jobs::JobInfo = serde_json::from_slice(&bytes).ok()?;
                if matches!(
                    job.state,
                    robotou_server::jobs::JobState::Starting
                        | robotou_server::jobs::JobState::Running
                ) || job.keeper.is_some()
                {
                    gone = false;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(gone)
}

impl ServerDir {
    fn new(name: &str) -> Self {
        Self::with_run_subdir(name, false)
    }

    fn with_run(name: &str) -> Self {
        Self::with_run_subdir(name, true)
    }

    fn with_run_subdir(name: &str, nested: bool) -> Self {
        let owner = tempfile::Builder::new()
            .prefix(&format!("robotou-{name}-"))
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let place = if nested {
            owner.path().join("run")
        } else {
            owner.path().to_path_buf()
        };
        let temp = owner.path().join("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        let state = Arc::new(ServerState::default());
        server_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(owner.path().to_path_buf(), Arc::downgrade(&state));
        Self {
            owner: Some(owner),
            place,
            jobs: Mutex::new(Vec::new()),
            state,
        }
    }

    fn track_job(&self, id: &str) {
        self.jobs.lock().unwrap().push(id.to_string());
    }

    fn cleanup_request<T: Send + 'static>(
        &self,
        name: &str,
        cleanup: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        self.cleanup_request_until(name, Instant::now() + Duration::from_secs(10), cleanup)
    }

    fn cleanup_request_until<T: Send + 'static>(
        &self,
        name: &str,
        deadline: Instant,
        cleanup: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        match common::run_cleanup_bounded(name, deadline, cleanup) {
            Some(result) => result,
            None => {
                self.state.cleanup_uncertain.store(true, Ordering::SeqCst);
                panic!("{name} did not finish before its cleanup deadline");
            }
        }
    }

    fn stop_jobs(&self, deadline: Instant) -> bool {
        let Ok(jobs) = self.jobs.lock().map(|jobs| jobs.clone()) else {
            return false;
        };
        loop {
            for id in &jobs {
                let _ = std::fs::write(self.place.join("jobs").join(id).join("stop"), "kill");
            }
            match tracked_jobs_gone(&self.place, &jobs) {
                Some(true) => return true,
                Some(false) | None if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Some(false) | None => return false,
            }
        }
    }
}

impl Deref for ServerDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.owner.as_ref().unwrap().path()
    }
}

impl Drop for ServerDir {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let jobs_stopped = self.stop_jobs(deadline);
        let root = self.owner.as_ref().map(|owner| owner.path().to_path_buf());
        let stopped = root
            .as_ref()
            .is_none_or(|root| common::stop_server(&self.place, root, &root.join("tmp"), deadline));
        if let Some(root) = &root {
            server_registry()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(root);
        }
        if self.state.cleanup_uncertain.load(Ordering::SeqCst) || !jobs_stopped || !stopped {
            // Never remove a runtime that may still have a live owner. Servers started through
            // production `start_apart` cannot be reaped here because it discards their Child;
            // any resulting zombie is reaped when this test binary exits.
            if let Some(owner) = self.owner.take() {
                let _ = owner.keep();
            }
        }
    }
}

#[test]
fn unreadable_job_metadata_is_not_completion() {
    let owner = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    let place = owner.path().join("run");
    std::fs::create_dir_all(place.join("jobs/owned/job.json")).unwrap();
    assert_eq!(tracked_jobs_gone(&place, &["owned".into()]), None);
}

#[cfg(unix)]
#[test]
fn an_unresponsive_server_command_is_killed_at_its_deadline() {
    use std::os::unix::net::UnixListener;

    let owner = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    let place = owner.path().join("run");
    std::fs::create_dir_all(&place).unwrap();
    std::fs::write(place.join("server.token"), "token").unwrap();
    let listener = UnixListener::bind(place.join("server.sock")).unwrap();
    let (accepted_tx, accepted_rx) = channel();
    let (release_tx, release_rx) = channel();
    let unresponsive = std::thread::spawn(move || {
        let _stream = listener.accept().unwrap().0;
        accepted_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
    });
    let since = Instant::now();
    let result = std::panic::catch_unwind(|| {
        server_until(
            &place,
            &["status"],
            Instant::now() + Duration::from_millis(300),
        )
    });
    accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    release_tx.send(()).unwrap();
    assert!(matches!(
        common::run_cleanup_bounded(
            "robotou-test-unresponsive-command-join",
            Instant::now() + Duration::from_secs(2),
            move || unresponsive.join()
        ),
        Some(Ok(()))
    ));
    assert!(
        result.is_err(),
        "the unresponsive command unexpectedly completed"
    );
    assert!(since.elapsed() < Duration::from_secs(2));
}

#[cfg(unix)]
fn unanswered_client_cleanup_keeps_its_directory(
    name: &str,
    cleanup: impl FnOnce(robotou_server::Client) -> std::io::Result<()> + Send + 'static,
) {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Welcome, VERSION};
    use std::os::unix::net::UnixListener;

    let dir = ServerDir::new(name);
    let path = dir.to_path_buf();
    let place = robotou_server::Place::at(&*dir);
    std::fs::write(place.token_path(), "token").unwrap();
    let listener = UnixListener::bind(place.socket_path()).unwrap();
    let (request_tx, request_rx) = channel();
    let (release_tx, release_rx) = channel();
    let unresponsive = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        assert_eq!(read_frame(&mut stream).unwrap().unwrap().kind, Kind::Hello);
        write_frame(
            &mut stream,
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    commit: None,
                    can: Vec::new(),
                    version: VERSION,
                    server: String::new(),
                    error: None,
                    info: None,
                },
            ),
        )
        .unwrap();
        assert_eq!(
            read_frame(&mut stream).unwrap().unwrap().kind,
            Kind::Request
        );
        request_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
    });
    let client = robotou_server::Client::connect(&place).unwrap();
    let cleanup_client = client.clone();
    let since = Instant::now();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dir.cleanup_request_until(
            "robotou-test-client-cleanup-timeout",
            Instant::now() + Duration::from_millis(300),
            move || cleanup(cleanup_client),
        )
    }));
    assert!(failed.is_err(), "the unanswered cleanup did not fail");
    assert!(since.elapsed() < Duration::from_secs(2));
    request_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    release_tx.send(()).unwrap();
    assert!(matches!(
        common::run_cleanup_bounded(
            "robotou-test-unanswered-client-join",
            Instant::now() + Duration::from_secs(2),
            move || unresponsive.join()
        ),
        Some(Ok(()))
    ));
    drop(client);
    drop(dir);
    assert!(
        path.exists(),
        "a timed-out cleanup lost its owned directory"
    );
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(unix)]
#[test]
fn unanswered_client_cleanup_requests_fail_and_keep_their_owned_directories() {
    unanswered_client_cleanup_keeps_its_directory("client-stop-timeout", |client| client.stop());
    unanswered_client_cleanup_keeps_its_directory("job-forget-timeout", |client| {
        client.job_forget("unanswered-job")
    });
    unanswered_client_cleanup_keeps_its_directory("client-kill-timeout", |client| {
        client.kill("unanswered-shell")
    });
}

#[cfg(unix)]
#[test]
fn an_uncertain_owned_command_keeps_the_directory_after_a_successful_stop() {
    let dir = ServerDir::new("uncertain-command");
    let path = dir.to_path_buf();
    let (stdout, writer) = std::io::pipe().unwrap();
    let mut holder = Command::new("sleep")
        .arg("60")
        .stdout(writer.try_clone().unwrap())
        .spawn()
        .unwrap();
    let mut command = Command::new("sh");
    command
        .args(["-c", "true"])
        .stdout(writer)
        .stderr(std::process::Stdio::piped())
        .env("TMPDIR", dir.join("tmp"));
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match common::run_child_with_output_bounded(
            child,
            stdout,
            stderr,
            Instant::now() + Duration::from_millis(300),
        ) {
            common::CommandOutcome::Complete(_) => {
                panic!("the retained pipe was treated as complete")
            }
            common::CommandOutcome::Uncertain => {
                mark_cleanup_uncertain(&dir);
                panic!("server command did not finish before its deadline");
            }
        }
    }));
    assert!(failed.is_err(), "the retained pipe was treated as complete");
    assert!(common::stop_server(
        &dir.place,
        &dir,
        &dir.join("tmp"),
        Instant::now() + Duration::from_secs(2),
    ));
    drop(dir);
    assert!(
        path.exists(),
        "command uncertainty did not retain the owner"
    );
    let _ = holder.kill();
    assert!(common::wait_child(
        &mut holder,
        Instant::now() + Duration::from_secs(2)
    ));
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn overlapping_temporary_owners_do_not_share_a_root() {
    let dir = ServerDir::new("overlap-owner");
    let dir_path = dir.to_path_buf();
    let (ready_tx, ready_rx) = channel();
    let (release_tx, release_rx) = channel();
    let peer = std::thread::spawn(move || {
        let peer = tempfile::Builder::new()
            .prefix("robotou-overlap-peer-")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let path = peer.path().to_path_buf();
        std::fs::write(path.join("marker"), "live").unwrap();
        ready_tx.send(path.clone()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(path.join("marker").exists());
    });
    let peer_path = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(!peer_path.starts_with(&dir_path));
    drop(dir);
    assert!(peer_path.join("marker").exists());
    release_tx.send(()).unwrap();
    assert!(matches!(
        common::run_cleanup_bounded(
            "robotou-test-overlap-peer-join",
            Instant::now() + Duration::from_secs(2),
            move || peer.join()
        ),
        Some(Ok(()))
    ));
}

#[cfg(unix)]
#[test]
fn a_normal_stop_request_is_bounded_when_the_server_never_replies() {
    use std::os::unix::net::UnixListener;

    let owner = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    let place = owner.path().join("run");
    let temp = owner.path().join("tmp");
    std::fs::create_dir_all(&place).unwrap();
    std::fs::create_dir_all(&temp).unwrap();
    std::fs::write(place.join("server.token"), "token").unwrap();
    let lock = std::fs::File::create(place.join("server.lock")).unwrap();
    lock.lock().unwrap();
    let listener = UnixListener::bind(place.join("server.sock")).unwrap();
    let (accepted_tx, accepted_rx) = channel();
    let (release_tx, release_rx) = channel();
    let unresponsive = std::thread::spawn(move || {
        let _stream = listener.accept().unwrap().0;
        accepted_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
    });
    let since = Instant::now();
    let stopped = common::stop_server(
        &place,
        owner.path(),
        &temp,
        Instant::now() + Duration::from_millis(300),
    );
    accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    release_tx.send(()).unwrap();
    assert!(matches!(
        common::run_cleanup_bounded(
            "robotou-test-normal-stop-join",
            Instant::now() + Duration::from_secs(2),
            move || unresponsive.join()
        ),
        Some(Ok(()))
    ));
    lock.unlock().unwrap();
    assert!(!stopped, "an unanswered stop was treated as successful");
    assert!(since.elapsed() < Duration::from_secs(2));
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_kept_shell_outlives_its_attach_and_shows_again() {
    let dir = ServerDir::new("server");
    assert_eq!(server(&dir, &["status"]).0, 3, "no server yet");

    let mut first = Attach::start(&dir, "kept-1");
    first.send(shell_and_sum().1);
    first.wait_for("42");
    drop(first);

    // The shell runs on, shown nowhere.
    wait_until("the session is not listed unshown", || {
        let (code, out) = server(&dir, &["list"]);
        let list = robotou_core::sessions::parse_list(&out);
        code == 0 && list.iter().any(|s| s.name == "kept-1" && s.clients == 0)
    });

    let (code, json) = server(&dir, &["workspaces"]);
    assert_eq!(code, 0);
    let listing: robotou_server::proto::WorkspaceList = serde_json::from_str(&json).unwrap();
    assert_eq!(
        listing.workspaces[0].root,
        owned_root(&dir).canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(listing.workspaces[0].sessions[0].session.name, "kept-1");
    assert_eq!(server(&dir, &["list"]).1.trim_end().split('\t').count(), 5);
    let mut again = Attach::start(&dir, "kept-1");
    again.wait_for("42");
    drop(again);

    assert_eq!(server(&dir, &["kill", "kept-1"]).0, 0);
    wait_until("the killed session is still listed", || {
        server(&dir, &["list"]).1.trim().is_empty()
    });
    assert_eq!(server(&dir, &["stop"]).0, 0);
    wait_until("the server did not stop", || {
        server(&dir, &["status"]).0 == 3
    });
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_kept_job_outlives_the_server_and_its_output_is_read_after() {
    let dir = ServerDir::new("job");
    let place = robotou_server::Place::at(&*dir);
    start_server(place.dir());
    let client = robotou_server::Client::connect(&place).unwrap();
    let argv: Vec<String> = if cfg!(windows) {
        [
            "cmd",
            "/c",
            "echo first& ping -n 5 127.0.0.1 >nul& echo second& exit 7",
        ]
        .map(String::from)
        .to_vec()
    } else {
        ["sh", "-c", "echo first; sleep 4; echo second; exit 7"]
            .map(String::from)
            .to_vec()
    };
    let cwd = dir.to_string_lossy().into_owned();
    let start_client = client.clone();
    let start_argv = argv.clone();
    let start_cwd = cwd.clone();
    let id = dir
        .cleanup_request("robotou-test-job-start", move || {
            start_client.job_start(&start_argv, &start_cwd, &Default::default(), "slow", "/w")
        })
        .unwrap();
    dir.track_job(&id);
    wait_until("the job started", || {
        server(&dir, &["jobs"])
            .1
            .contains(&format!("{id}\trunning"))
    });
    // The server goes (as for an upgrade) while the job runs: the job's keeper is apart from it.
    drop(client);
    assert_eq!(server(&dir, &["stop"]).0, 0);
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
    assert!(
        server(&dir, &["jobs"])
            .1
            .contains(&format!("{id}\trunning")),
        "{}",
        server(&dir, &["jobs"]).1
    );
    // Read after, from the files: all of it, and its end.
    let (code, out) = server(&dir, &["logs", &id, "--follow"]);
    assert!(out.contains("first") && out.contains("second"), "{out:?}");
    assert_eq!(code, 7);
    assert!(server(&dir, &["jobs"])
        .1
        .contains(&format!("{id}\tended 7")));
    // And through a server started again.
    start_server(place.dir());
    let client = robotou_server::Client::connect(&place).unwrap();
    let jobs_client = client.clone();
    let jobs = dir
        .cleanup_request("robotou-test-jobs", move || jobs_client.jobs(Some("/w")))
        .unwrap();
    assert_eq!(jobs[0].code, Some(7));
    let forget_client = client.clone();
    let forget_id = id.clone();
    dir.cleanup_request("robotou-test-job-forget", move || {
        forget_client.job_forget(&forget_id)
    })
    .unwrap();
    let stop_client = client.clone();
    dir.cleanup_request("robotou-test-client-stop", move || stop_client.stop())
        .unwrap();
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
}

/// Whether a file under `dir` holds `text`.
fn in_a_file(dir: &Path, text: &str) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            return in_a_file(&path, text);
        }
        std::fs::read(&path).is_ok_and(|b| String::from_utf8_lossy(&b).contains(text))
    })
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_kept_job_gets_the_clients_environment_and_it_is_in_no_file() {
    let dir = ServerDir::new("env");
    let place = robotou_server::Place::at(&*dir);
    let key = "robotou-test-key-5521";
    let mut environment = robotou_server::proto::Environment::here();
    environment.0.insert("ROBOTOU_TEST_KEY".into(), key.into());
    start_server(place.dir());
    let client = robotou_server::Client::connect(&place)
        .and_then(|c| c.with_environment(environment))
        .unwrap();
    // Says whether it has the key, and runs on while the files are looked at.
    let argv: Vec<String> = if cfg!(windows) {
        [
            "cmd",
            "/c",
            "(if defined ROBOTOU_TEST_KEY echo has-it)& ping -n 60 127.0.0.1 >nul",
        ]
        .map(String::from)
        .to_vec()
    } else {
        ["sh", "-c", "echo ${ROBOTOU_TEST_KEY:+has-it}; sleep 60"]
            .map(String::from)
            .to_vec()
    };
    let cwd = dir.to_string_lossy().into_owned();
    let start_client = client.clone();
    let start_argv = argv.clone();
    let start_cwd = cwd.clone();
    let id = dir
        .cleanup_request("robotou-test-environment-job-start", move || {
            start_client.job_start(&start_argv, &start_cwd, &Default::default(), "env", "/w")
        })
        .unwrap();
    dir.track_job(&id);
    wait_until("the job has the key", || {
        server(&dir, &["logs", &id]).1.contains("has-it")
    });
    assert!(in_a_file(&dir, "has-it"), "its files are looked at");
    assert!(!in_a_file(&dir, key), "the key was written to disk");
    let signal_client = client.clone();
    let signal_id = id.clone();
    dir.cleanup_request("robotou-test-job-signal", move || {
        signal_client.job_signal(&signal_id, robotou_server::proto::Signal::Kill)
    })
    .unwrap();
    wait_until("the job ended", || {
        !server(&dir, &["jobs"]).1.contains("running")
    });
    let stop_client = client.clone();
    dir.cleanup_request("robotou-test-client-stop", move || stop_client.stop())
        .unwrap();
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn the_local_link_starts_the_server_and_starts_it_again_when_it_went() {
    let dir = ServerDir::new("link");
    run_isolated_test(&dir, "local_link_auto_start_subprocess", "local-link");
}

#[test]
#[ignore = "isolated helper for the local-link auto-start regression"]
fn local_link_auto_start_subprocess() {
    use robotou_remote::server_files::Link;

    let Some(root) = isolated_root("local-link") else {
        return;
    };
    let place = robotou_server::Place::at(&root);
    let command_place = place.clone();
    let link = robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        let local = robotou_server::local::connect_at(&place, Path::new(EXE), environment)?;
        assert_eq!(local.on_a_thread, None);
        Ok(Link::client(local.client))
    });
    let argv = ["git", "--version"].map(String::from);
    let run = || {
        let wait = Duration::from_secs(20);
        let ran = link.with(|c| c.run(&argv, "", &Default::default(), b"", wait));
        String::from_utf8_lossy(&ran.unwrap().stdout).into_owned()
    };
    assert!(run().starts_with("git version"));
    assert_eq!(server(command_place.dir(), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(command_place.dir(), &["status"]).0 == 3
    });
    assert!(run().starts_with("git version"));
    assert_eq!(server(command_place.dir(), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(command_place.dir(), &["status"]).0 == 3
    });
}

fn git_median(host: &dyn robotou_git::GitHost, repo: &Path) -> Duration {
    let mut took: Vec<Duration> = (0..51)
        .map(|_| {
            let since = Instant::now();
            let out = host.run(repo, &["status", "--porcelain"]).unwrap();
            assert_eq!(out.code, Some(0));
            since.elapsed()
        })
        .collect();
    took.sort();
    took[25]
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn git_on_this_machine_runs_through_the_server() {
    use robotou_git::{GitHost as _, GitRepo, LocalGit};
    use robotou_remote::server_files::Link;
    let dir = ServerDir::with_run("git");
    let repo = dir.join("a repo é");
    std::fs::create_dir_all(&repo).unwrap();
    start_server(&dir.join("run"));
    let place = robotou_server::Place::at(dir.join("run"));
    let link = robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        let local = robotou_server::local::connect_at(&place, Path::new(EXE), environment)?;
        assert_eq!(local.on_a_thread, None);
        Ok(Link::client(local.client))
    });
    let git = std::sync::Arc::new(robotou_remote::git::LocalServerGit::new(
        std::sync::Arc::new(link),
    ));
    let setup_git = git.clone();
    let setup_repo = repo.clone();
    let absent = dir.join("absent");
    let found = dir.cleanup_request("robotou-test-git-setup", move || {
        assert!(setup_git.available());
        assert_eq!(
            setup_git.run(&setup_repo, &["init", "-q"]).unwrap().code,
            Some(0)
        );
        std::fs::write(setup_repo.join("new.txt"), "one\n").unwrap();
        let found = GitRepo::discover_with(&setup_repo, setup_git.clone()).expect("a repository");
        assert!(robotou_core::same_file(&found.root, &setup_repo));
        let changes = found.status().unwrap();
        assert_eq!(changes.len(), 1);
        assert!(changes[0].path.ends_with("new.txt"));
        assert!(setup_git.run(&absent, &["status"]).is_err());
        found
    });

    // How much longer than as a child of robotou (printed, not checked: CI's machines vary).
    let child_repo = repo.clone();
    let child = dir.cleanup_request("robotou-test-local-git-median", move || {
        git_median(&LocalGit, &child_repo)
    });
    let server_git = git.clone();
    let server_repo = repo.clone();
    let server_took = dir.cleanup_request("robotou-test-server-git-median", move || {
        git_median(&*server_git, &server_repo)
    });
    println!("git status: {child:?} as a child, {server_took:?} through the server");

    drop((found, git));
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(&dir.join("run"), &["status"]).0 == 3
    });
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_large_tree_is_listed_through_the_server() {
    use robotou_core::workspace_fs::{FileSystemBackend, LocalBackend};
    use robotou_remote::server_files::{Link, ServerFiles};
    let dir = ServerDir::with_run("walk");
    let project = dir.join("project");
    for d in 0..500 {
        let folder = project.join(format!("module-{:02}/part-{d:03}", d % 50));
        std::fs::create_dir_all(&folder).unwrap();
        for f in 0..100 {
            std::fs::write(folder.join(format!("some_file_name_{f}.rs")), "").unwrap();
        }
    }
    start_server(&dir.join("run"));
    let place = robotou_server::Place::at(dir.join("run"));
    let link = std::sync::Arc::new(robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        robotou_server::local::connect_at(&place, Path::new(EXE), environment)
            .map(|local| Link::client(local.client))
    }));
    let median = |files: &dyn FileSystemBackend| {
        let mut took: Vec<Duration> = (0..11)
            .map(|_| {
                let since = std::time::Instant::now();
                assert_eq!(files.list_files(100_000).unwrap().len(), 50_000);
                since.elapsed()
            })
            .collect();
        took.sort();
        took[5]
    };
    let here_files = LocalBackend::new(&project);
    let here = dir.cleanup_request("robotou-test-local-walk-median", move || {
        median(&here_files)
    });
    let through_files = ServerFiles::on(link, &project.to_string_lossy());
    let through = dir.cleanup_request("robotou-test-server-walk-median", move || {
        median(&through_files)
    });
    // Printed, not checked: CI's machines vary.
    println!("50,000 files: {here:?} here, {through:?} through the server");
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(&dir.join("run"), &["status"]).0 == 3
    });
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_file_is_opened_and_saved_through_the_server() {
    let dir = ServerDir::with_run("open");
    run_isolated_test(&dir, "file_save_auto_restart_subprocess", "file-save");
}

#[test]
#[ignore = "isolated helper for the file-save auto-restart regression"]
fn file_save_auto_restart_subprocess() {
    use robotou_remote::server_files::{HereFiles, Link};
    use robotou_server::files::{Direct, TextFiles};
    use robotou_server::proto::WriteBase;

    let Some(dir) = isolated_root("file-save") else {
        return;
    };
    let file = dir.join("big.txt");
    let text = vec![b'x'; 1024 * 1024];
    let place = robotou_server::Place::at(dir.join("run"));
    let link = std::sync::Arc::new(robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        robotou_server::local::connect_at(&place, Path::new(EXE), environment)
            .map(|local| Link::client(local.client))
    }));
    let through = HereFiles::new(link);
    let version = through.write(&file, WriteBase::New, text.clone());
    let version = version.unwrap().unwrap();
    assert!(std::fs::read(&file).unwrap() == text);
    let times = |files: &dyn TextFiles| {
        let median = |op: &dyn Fn()| {
            let mut took: Vec<Duration> = (0..21)
                .map(|_| {
                    let since = Instant::now();
                    op();
                    since.elapsed()
                })
                .collect();
            took.sort();
            took[10]
        };
        let read = median(&|| assert!(files.read(&file, 2_000_000).unwrap() == text));
        let write = median(&|| {
            let written = files.write(&file, WriteBase::Any, text.clone());
            assert!(written.unwrap().is_ok());
        });
        (read, write)
    };
    // Printed, not checked: CI's machines vary.
    println!("1 MB, opened and saved: {:?} here", times(&Direct));
    println!("1 MB, opened and saved: {:?} through it", times(&through));

    // The server stopped meanwhile: the next file operation starts it again.
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(&dir.join("run"), &["status"]).0 == 3
    });
    std::fs::write(&file, "theirs").unwrap();
    let refused = through.write(&file, WriteBase::Version(version), text.clone());
    assert!(refused.unwrap().is_err());
    assert_eq!(through.read(&file, 10).unwrap(), b"theirs");
    through.make_folders(&dir.join("a/b/c")).unwrap();
    assert!(dir.join("a/b/c").is_dir());
    let missing = through.read(&dir.join("missing"), 10).unwrap_err();
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    let large = through.read(&file, 3).unwrap_err();
    assert_eq!(large.kind(), std::io::ErrorKind::FileTooLarge);
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(&dir.join("run"), &["status"]).0 == 3
    });
}

/// A terminal pane as robotou has it, with its shells kept, drawn once so that they start.
fn kept_pane(state: Option<&serde_json::Value>, root: &Path) -> robotou_term::TerminalPane {
    use robotou_core::Pane as _;
    let mut pane = match state {
        Some(state) => robotou_term::TerminalPane::from_state(state),
        None => robotou_term::TerminalPane::new(root.to_path_buf()),
    };
    let mut ctx = robotou_core::Ctx::new();
    pane.run_command("term.keep_running", &["on".into()], &mut ctx);
    let area = ratatui::layout::Rect::new(0, 0, 100, 24);
    pane.render(
        area,
        &mut ratatui::buffer::Buffer::empty(area),
        true,
        &mut Vec::new(),
    );
    pane
}

#[cfg(unix)]
fn real_bash_home(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let home = root.join("home");
    let data = home.join("data");
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir(root.join("tmp")).unwrap();
    for dir in [&home, &data] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // These tests compare a single row and the popup to the right of the caret.
    // A prompt containing a long TMPDIR can wrap the command or clip the popup.
    std::fs::write(
        home.join(".bashrc"),
        b"PS1='test> '\nHISTFILE=\"$HOME/.bash_history\"\n",
    )
    .unwrap();
    home
}

#[cfg(unix)]
#[test]
#[ignore = "starts real Bash in a PTY; run explicitly"]
fn real_bash_pane_draws_and_accepts_a_history_suggestion() {
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier};
    use robotou_core::{Ctx, Pane as _};

    const CHILD: &str = "ROBOTOU_REAL_BASH_GHOST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let owner = tempfile::Builder::new()
            .prefix("robotou-real-bash-ghost-")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let workspace = owner.path().join("workspace");
        let home = real_bash_home(owner.path());
        std::fs::create_dir_all(&workspace).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "real_bash_pane_draws_and_accepts_a_history_suggestion",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, &workspace)
            .env(robotou_core::config::HOME_ENV, &home)
            .env("HOME", &home)
            .env("SHELL", "/bin/bash")
            .env("TMPDIR", owner.path().join("tmp"))
            .status()
            .unwrap();
        owner
            .close()
            .expect("remove the isolated Bash home and history");
        assert!(status.success(), "isolated real-Bash pane test failed");
        return;
    }

    let workspace = PathBuf::from(std::env::var_os(CHILD).unwrap());
    assert!(robotou_term::default_shell().ends_with("bash"));
    let data_dir = robotou_core::config::data_dir().unwrap();
    let launch = robotou_server::shell_launch::ShellLaunch::plan(
        robotou_server::shell_launch::ShellLaunchOptions {
            shell: &robotou_term::default_shell(),
            data_dir: &data_dir,
            integration: true,
            load_bash_completion: true,
            history_exclude: &[],
        },
    );
    assert!(launch.integration.is_ok(), "launch plan: {launch:?}");
    let area = Rect::new(0, 0, 120, 24);
    let mut pane = robotou_term::TerminalPane::new(workspace);
    let mut ctx = Ctx::new();
    pane.run_command("term.configure_suggestions", &["on".into()], &mut ctx);

    type PaneCondition = dyn FnMut(&mut robotou_term::TerminalPane, &Buffer) -> bool;

    let render = |pane: &mut robotou_term::TerminalPane| {
        pane.tick();
        let mut buffer = Buffer::empty(area);
        pane.render(area, &mut buffer, true, &mut Vec::new());
        buffer
    };
    let wait =
        |what: &str, pane: &mut robotou_term::TerminalPane, mut condition: Box<PaneCondition>| {
            let deadline = Instant::now() + Duration::from_secs(25);
            loop {
                let buffer = render(pane);
                if condition(pane, &buffer) {
                    return buffer;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}: recent={:?}, buffer={buffer:?}",
                    pane.recent_output(24)
                );
                std::thread::yield_now();
            }
        };
    let type_text = |pane: &mut robotou_term::TerminalPane, text: &str, ctx: &mut Ctx| {
        let mut typed = String::new();
        for character in text.chars() {
            assert_eq!(
                pane.handle_key(
                    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                    ctx
                ),
                robotou_core::Handled::Yes
            );
            typed.push(character);
            let deadline = Instant::now() + Duration::from_secs(25);
            while !pane.assistance_ready() {
                let _ = render(pane);
                assert!(
                    Instant::now() < deadline,
                    "input did not settle for {typed:?}"
                );
                std::thread::yield_now();
            }
        }
    };

    let _ = wait(
        "Bash's first prompt",
        &mut pane,
        Box::new(|pane, _| pane.assistance_ready()),
    );
    let command = "printf 'ok-%s\\n' ghost-accept";
    type_text(&mut pane, command, &mut ctx);
    let _ = wait(
        "Bash to repaint the recorded command",
        &mut pane,
        Box::new(move |_, buffer| {
            robotou_core::caret::position(buffer, area).is_some_and(|caret| {
                let row: String = (0..area.width)
                    .map(|x| buffer[(x, caret.y)].symbol())
                    .collect();
                row.contains(command)
            })
        }),
    );
    let _ = wait(
        "the report for the command to be accepted",
        &mut pane,
        Box::new(move |pane, _| pane.assistance_report_matches(command)),
    );
    pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut ctx);
    let _ = wait(
        "the first command output and next prompt",
        &mut pane,
        Box::new(|pane, _| {
            pane.assistance_ready()
                && pane
                    .recent_output(12)
                    .is_some_and(|text| text.matches("ok-ghost-accept").count() >= 1)
        }),
    );
    let _ = wait(
        "the command to enter the filtered history ring",
        &mut pane,
        Box::new(move |pane, _| pane.assistance_history_contains(command)),
    );

    let prefix = "printf ";
    let suffix = &command[prefix.len()..];
    type_text(&mut pane, prefix, &mut ctx);
    // The whole suffix, in grey, from the cursor on, and nothing grey after it. The caret stays on
    // the cursor cell, which is not dimmed.
    let ghost_at_cursor = move |buffer: &Buffer| {
        robotou_core::caret::position(buffer, area).is_some_and(|caret| {
            let end = caret.x + suffix.len() as u16;
            end < area.width
                && (caret.x..end).all(|x| buffer[(x, caret.y)].fg == Color::DarkGray)
                && (caret.x + 1..end).all(|x| buffer[(x, caret.y)].modifier.contains(Modifier::DIM))
                && (caret.x..end)
                    .map(|x| buffer[(x, caret.y)].symbol())
                    .collect::<String>()
                    == suffix
                && (end..area.width).all(|x| buffer[(x, caret.y)].symbol() == " ")
        })
    };
    let _ = wait(
        "the exact grey history suffix at the cursor",
        &mut pane,
        Box::new(move |_, buffer| ghost_at_cursor(buffer)),
    );

    pane.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &mut ctx);
    // Bash repaints the line as the whole command with the cursor right after it: one extra byte
    // would move the cursor or show on the row.
    let _ = wait(
        "Bash's repaint of exactly the accepted bytes",
        &mut pane,
        Box::new(move |_, buffer| {
            // Compared by cells, so whatever the prompt looks like does not matter: the command
            // (ASCII, one cell per byte) ends at the cursor, and nothing follows it.
            robotou_core::caret::position(buffer, area).is_some_and(|caret| {
                let Some(start) = caret.x.checked_sub(command.len() as u16) else {
                    return false;
                };
                (start..caret.x)
                    .map(|x| buffer[(x, caret.y)].symbol())
                    .collect::<String>()
                    == command
                    && (caret.x..area.width).all(|x| buffer[(x, caret.y)].symbol() == " ")
                    && (start..area.width).all(|x| buffer[(x, caret.y)].fg != Color::DarkGray)
            })
        }),
    );
    pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut ctx);
    let _ = wait(
        "the accepted command's own output line",
        &mut pane,
        Box::new(|pane, _| {
            pane.recent_output(20).is_some_and(|text| {
                text.lines()
                    .filter(|line| line.trim_end() == "ok-ghost-accept")
                    .count()
                    >= 2
            })
        }),
    );

    // Dropping a direct pane owns and terminates its Bash child.
    drop(pane);
}

#[cfg(unix)]
#[test]
#[ignore = "starts real Bash in a PTY; run explicitly"]
fn real_bash_ctrl_space_completes_a_path_without_running_it() {
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;
    use robotou_core::{Ctx, Pane as _};

    const CHILD: &str = "ROBOTOU_REAL_BASH_POPUP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let owner = tempfile::Builder::new()
            .prefix("robotou-real-bash-popup-")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let workspace = owner.path().join("workspace");
        let home = real_bash_home(owner.path());
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("with space.txt"), "popup-ok\n").unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "real_bash_ctrl_space_completes_a_path_without_running_it",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, &workspace)
            .env(robotou_core::config::HOME_ENV, &home)
            .env("HOME", &home)
            .env("SHELL", "/bin/bash")
            .env("TMPDIR", owner.path().join("tmp"))
            .status()
            .unwrap();
        owner
            .close()
            .expect("remove the isolated Bash home and history");
        assert!(status.success(), "isolated real-Bash popup test failed");
        return;
    }

    let workspace = PathBuf::from(std::env::var_os(CHILD).unwrap());
    assert!(robotou_term::default_shell().ends_with("bash"));
    let data_dir = robotou_core::config::data_dir().unwrap();
    let launch = robotou_server::shell_launch::ShellLaunch::plan(
        robotou_server::shell_launch::ShellLaunchOptions {
            shell: &robotou_term::default_shell(),
            data_dir: &data_dir,
            integration: true,
            load_bash_completion: true,
            history_exclude: &[],
        },
    );
    assert!(launch.integration.is_ok(), "launch plan: {launch:?}");
    let area = Rect::new(0, 0, 120, 24);
    let mut pane = robotou_term::TerminalPane::new(workspace);
    let mut ctx = Ctx::new();
    pane.run_command("term.configure_suggestions", &["on".into()], &mut ctx);
    let render = |pane: &mut robotou_term::TerminalPane| {
        pane.tick();
        let mut buffer = Buffer::empty(area);
        pane.render(area, &mut buffer, true, &mut Vec::new());
        buffer
    };
    let wait =
        |what: &str,
         pane: &mut robotou_term::TerminalPane,
         condition: &mut dyn FnMut(&mut robotou_term::TerminalPane, &Buffer) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(25);
            loop {
                let buffer = render(pane);
                if condition(pane, &buffer) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}: {:?}",
                    pane.recent_output(24)
                );
                std::thread::yield_now();
            }
        };
    wait("Bash prompt", &mut pane, &mut |pane, _| {
        pane.assistance_ready()
    });
    for character in "cat with".chars() {
        pane.handle_key(
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            &mut ctx,
        );
        wait("settled edit", &mut pane, &mut |pane, _| {
            pane.assistance_ready()
        });
    }
    wait(
        "completion presentation agreement",
        &mut pane,
        &mut |pane, _| {
            pane.assistance_report_matches("cat with") && pane.assistance_completion_ready()
        },
    );
    pane.handle_key(
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
        &mut ctx,
    );
    wait("path popup row", &mut pane, &mut |_, buffer| {
        (0..area.height).any(|row| {
            (0..area.width)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
                .contains("with space.txt")
        })
    });
    pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut ctx);
    let completed = r"cat with\ space.txt";
    wait("Bash exact repaint", &mut pane, &mut |_, buffer| {
        robotou_core::caret::position(buffer, area).is_some_and(|caret| {
            let Some(start) = caret.x.checked_sub(completed.len() as u16) else {
                return false;
            };
            (start..caret.x)
                .map(|x| buffer[(x, caret.y)].symbol())
                .collect::<String>()
                == completed
        })
    });
    pane.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut ctx);
    wait("cat output", &mut pane, &mut |pane, _| {
        pane.recent_output(20)
            .is_some_and(|text| text.lines().any(|line| line.trim() == "popup-ok"))
    });
    drop(pane);
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn kept_shells_outlive_their_pane_and_are_not_shared() {
    use robotou_core::Pane as _;
    let dir = ServerDir::with_run("kept");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let run = dir.join("run");
    start_server(&run);
    robotou_term::kept::use_server_at(robotou_server::Place::at(run.clone()), EXE.into());
    let mut ctx = robotou_core::Ctx::new();
    let names = |pane: &robotou_term::TerminalPane| -> Vec<String> {
        pane.kept_sessions().into_iter().map(|(_, k)| k).collect()
    };
    let alive = |name: &str| robotou_term::kept::list().iter().any(|s| s.name == name);
    let shows = |pane: &mut robotou_term::TerminalPane| {
        pane.tick();
        let shown = pane.recent_output(20).unwrap_or_default();
        shown.contains("kept-marker")
    };

    let mut first = kept_pane(None, &project);
    let name = names(&first)[0].clone();
    wait_until("the shell is shown", || {
        first.tick();
        robotou_term::kept::attached(&name)
    });
    let (code, json) = server(&run, &["workspaces"]);
    assert_eq!(code, 0);
    let listing: robotou_server::proto::WorkspaceList = serde_json::from_str(&json).unwrap();
    assert_eq!(
        listing.workspaces[0].root,
        project.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(listing.workspaces[0].sessions[0].session.name, name);
    let (returned_first, returned_ctx) =
        dir.cleanup_request("robotou-test-term-paste", move || {
            first.run_command("term.paste", &["echo kept-marker".into()], &mut ctx);
            (first, ctx)
        });
    first = returned_first;
    ctx = returned_ctx;
    wait_until("the shell echoes", || shows(&mut first));
    let state = first.save_state();

    // A second robotou in the same folder, resuming the same session, gets a shell of its own.
    let mut second = kept_pane(Some(&state), &project);
    let other = names(&second)[0].clone();
    assert_ne!(other, name, "the shell the first one shows is left to it");
    // Asked for by name (the Sessions tab), it is shown there too, in one sub-tab.
    for _ in 0..2 {
        let attach_name = name.clone();
        let (returned_second, returned_ctx) =
            dir.cleanup_request("robotou-test-term-attach-kept", move || {
                second.run_command(
                    "term.attach_kept",
                    std::slice::from_ref(&attach_name),
                    &mut ctx,
                );
                (second, ctx)
            });
        second = returned_second;
        ctx = returned_ctx;
        assert_eq!(names(&second), [other.clone(), name.clone()]);
    }
    wait_until("it is shown in both", || shows(&mut second));
    // Its own shell starts in the background: closing the pane first would leave none to keep.
    wait_until("the second shell started", || alive(&other));

    // Both go, as with `detach`: the shells stay, and the next start shows the first one again.
    drop(first);
    drop(second);
    wait_until("nothing shows it", || !robotou_term::kept::attached(&name));
    assert!(alive(&name) && alive(&other));
    let mut again = kept_pane(Some(&state), &project);
    assert_eq!(names(&again), std::slice::from_ref(&name));
    wait_until("its screen is back", || shows(&mut again));

    // `quit` ends its shells, not another robotou's. The action reaches Client::kill, so run it
    // through the owner's deadline boundary and return the pane only after the request completes.
    let (again, _ctx) = dir.cleanup_request("robotou-test-end-kept", move || {
        again.run_command("term.end_kept", &[], &mut ctx);
        (again, ctx)
    });
    wait_until("the shell ended", || !alive(&name));
    assert!(alive(&other));
    drop(again);
    assert_eq!(server(&run, &["stop"]).0, 0);
    wait_until("the server stopped", || server(&run, &["status"]).0 == 3);
}
