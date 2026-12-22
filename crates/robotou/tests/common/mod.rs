//! The PTY harness shared by the terminal tests: starts the real binary in a pseudo terminal,
//! keeps its screen with a terminal emulator, and answers the queries a real terminal would.
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

/// The PTY input, shared by the test (key presses) and the reader (answers to queries).
type Input = Arc<Mutex<Box<dyn Write + Send>>>;

const ROWS: u16 = 30;
const COLS: u16 = 100;
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// The emulator of the outer terminal, keeping what the app asked it to copy.
type Screen = vt100::Parser<Copies>;

/// The data (base64, as sent) of each OSC 52 copy the app sent to the outer terminal.
#[derive(Default)]
struct Copies(Vec<String>);

impl vt100::Callbacks for Copies {
    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        self.0.push(String::from_utf8_lossy(data).into_owned());
    }
}

fn nonzero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).expect("screen size is not zero")
}

/// The app running in a PTY, with a terminal emulator that keeps its screen.
pub struct App {
    child: Box<dyn Child + Send + Sync>,
    home: PathBuf,
    server_dir: PathBuf,
    temp_dir: PathBuf,
    input: Input,
    /// Kept open for the whole run; closing it ends the session on some platforms.
    _master: Box<dyn MasterPty + Send>,
    screen: Arc<Mutex<Screen>>,
    users: Vec<ScratchUser>,
    teardown_timeout: Duration,
}

impl App {
    /// Starts robotou in `project` with its data under `home`. `fresh` ignores the saved session.
    pub fn start(project: &Path, home: &Path, session: &str, fresh: bool) -> App {
        App::start_with(project, home, session, fresh, &[])
    }

    /// [`App::start`] with more environment variables.
    pub fn start_with(
        project: &Path,
        home: &Path,
        session: &str,
        fresh: bool,
        env: &[(&str, &Path)],
    ) -> App {
        let mut args = vec!["--session", session];
        if fresh {
            args.push("--fresh");
        }
        App::start_args(project, home, &args, env)
    }

    /// Starts robotou in `project` with exactly `args`, its data under `home`.
    pub fn start_args(project: &Path, home: &Path, args: &[&str], env: &[(&str, &Path)]) -> App {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pseudo terminal");
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_robotou"));
        cmd.args(args);
        let requested_server = env.iter().find_map(|(name, value)| {
            (*name == "ROBOTOU_SERVER_DIR").then(|| (*value).to_path_buf())
        });
        let server_dir = requested_server.unwrap_or_else(|| home.join("run"));
        let temp_dir = home.join("tmp");
        std::fs::create_dir_all(&temp_dir).expect("create child temporary directory");
        cmd.cwd(project);
        // This harness reads a VT screen even when run from a desktop session.
        cmd.env("ROBOTOU_DISPLAY", "tui");
        cmd.env("TERM", "xterm-256color");
        cmd.env_remove(robotou_core::config::HOME_ENV);
        cmd.env_remove("ROBOTOU_SERVER_DIR");
        cmd.env_remove("ROBOTOU_SINGLE_INSTANCE");
        cmd.env_remove("ROBOTOU_DRAFT_KEY_FILE");
        cmd.env_remove("ROBOTOU_REMOTE_DRAFTS");
        cmd.env(robotou_core::config::HOME_ENV, home);
        cmd.env("ROBOTOU_SERVER_DIR", &server_dir);
        cmd.env("TMPDIR", &temp_dir);
        #[cfg(windows)]
        {
            cmd.env("TEMP", &temp_dir);
            cmd.env("TMP", &temp_dir);
        }
        for (name, value) in env {
            if *name != "ROBOTOU_SERVER_DIR" && *name != robotou_core::config::HOME_ENV {
                cmd.env(name, value);
            }
        }
        let child = pair.slave.spawn_command(cmd).expect("start robotou");
        // The parent must not keep the slave open, or the reader never sees the end of output.
        drop(pair.slave);
        let reader = pair.master.try_clone_reader().expect("PTY reader");
        let input: Input = Arc::new(Mutex::new(pair.master.take_writer().expect("PTY writer")));
        let screen = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            nonzero(ROWS),
            nonzero(COLS),
            0,
            Copies::default(),
        )));
        spawn_reader(reader, Arc::clone(&input), Arc::clone(&screen));
        App {
            child,
            home: home.to_path_buf(),
            server_dir,
            temp_dir,
            input,
            _master: pair.master,
            screen,
            users: [home, project]
                .into_iter()
                .filter_map(ScratchUser::for_path)
                .collect(),
            teardown_timeout: Duration::from_secs(10),
        }
    }

    #[cfg(test)]
    fn set_teardown_timeout(&mut self, timeout: Duration) {
        self.teardown_timeout = timeout;
    }

    /// The input side a shell would resume reading after robotou exits.
    #[cfg(target_os = "linux")]
    pub fn shell_input(&self) -> std::fs::File {
        std::fs::File::open(self._master.tty_name().expect("PTY slave name")).unwrap()
    }

    pub fn contents(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    /// The data (base64) of each OSC 52 copy the app sent to this terminal, oldest first.
    pub fn copies(&self) -> Vec<String> {
        self.screen.lock().unwrap().callbacks().0.clone()
    }

    /// Waits until the screen shows `text`; on timeout fails with the screen as it is.
    pub fn wait_for(&self, text: &str) {
        self.wait_for_within(text, TIMEOUT);
    }

    /// [`App::wait_for`] with a timeout of its own, for something slow (a download).
    pub fn wait_for_within(&self, text: &str, timeout: Duration) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if self.contents().contains(text) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "screen did not show {text:?} within {timeout:?}:\n{}",
            self.contents()
        );
    }

    /// Waits until the screen no longer shows `text`; on timeout fails with the screen.
    pub fn wait_gone(&self, text: &str) {
        let start = Instant::now();
        while start.elapsed() < TIMEOUT {
            if !self.contents().contains(text) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "screen still showed {text:?} after {TIMEOUT:?}:\n{}",
            self.contents()
        );
    }

    pub fn quit(&mut self) {
        self.send(b"\x1bq");
        self.wait_for("Quit robotou?");
        self.send(b"y");
    }

    pub fn send(&mut self, bytes: &[u8]) {
        let mut input = self.input.lock().unwrap();
        input.write_all(bytes).expect("write to the PTY");
        input.flush().expect("flush the PTY");
        drop(input);
        // Separate presses, so an Escape prefix is not read as a lone Escape key or vice versa.
        thread::sleep(Duration::from_millis(150));
    }

    /// Simulate a lost TUI without also stopping this test's project server.
    #[cfg(any(target_os = "linux", windows))]
    pub fn kill_display(&mut self) {
        self.child.kill().expect("kill the PTY client");
        assert!(!self.wait_exit());
    }

    /// Waits for the process to end and returns whether it succeeded.
    pub fn wait_exit(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < TIMEOUT {
            if let Some(status) = self.child.try_wait().expect("poll robotou") {
                return status.success();
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        panic!(
            "robotou did not exit within {TIMEOUT:?}:\n{}",
            self.contents()
        );
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let deadline = Instant::now() + self.teardown_timeout;
        let mut child_gone = false;
        match self.child.try_wait() {
            Ok(Some(_)) => child_gone = true,
            Ok(None) => {
                let _ = self.child.kill();
                while Instant::now() < deadline {
                    match self.child.try_wait() {
                        Ok(Some(_)) => {
                            child_gone = true;
                            break;
                        }
                        Ok(None) => thread::sleep(Duration::from_millis(20)),
                        Err(_) => break,
                    }
                }
            }
            Err(_) => {}
        }
        let server_gone = stop_server(&self.server_dir, &self.home, &self.temp_dir, deadline);
        let confirmed_gone = child_gone && server_gone;
        for user in self.users.drain(..) {
            user.finish(confirmed_gone);
        }
    }
}

/// Runs shutdown helpers only against the explicitly owned place. Every wait shares one deadline;
/// cleanup is best-effort and must not panic while another panic is already unwinding.
pub fn stop_server(server_dir: &Path, home: &Path, temp_dir: &Path, deadline: Instant) -> bool {
    let mut command = Command::new(env!("CARGO_BIN_EXE_robotou"));
    command
        .args(["server", "stop"])
        .env_remove(robotou_core::config::HOME_ENV)
        .env_remove("ROBOTOU_SERVER_DIR")
        .env(robotou_core::config::HOME_ENV, home)
        .env("ROBOTOU_SERVER_DIR", server_dir)
        .env("TMPDIR", temp_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.env("TEMP", temp_dir).env("TMP", temp_dir);
    let command_succeeded = matches!(
        run_command_bounded(&mut command, deadline),
        CommandOutcome::Complete(output) if output.status.success()
    );
    command_succeeded && wait_server_gone(server_dir, deadline)
}

/// Waits for a cleanup child within `deadline`, killing and reaping it on timeout.
pub fn wait_child(child: &mut std::process::Child, deadline: Instant) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Err(_) => return false,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let kill_deadline = Instant::now() + Duration::from_secs(1);
                while Instant::now() < kill_deadline {
                    match child.try_wait() {
                        Ok(Some(_)) => return false,
                        Ok(None) => thread::sleep(Duration::from_millis(20)),
                        Err(_) => return false,
                    }
                }
                return false;
            }
        }
    }
}

/// Runs a fallible cleanup request on a separate thread and waits only until `deadline`.
/// A timed-out task is deliberately detached, retaining everything moved into it.
pub fn run_cleanup_bounded<T: Send + 'static>(
    name: &str,
    deadline: Instant,
    cleanup: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = tx.send(cleanup());
        })
        .ok()?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let result = rx.recv_timeout(remaining).ok();
    // A completed task needs no join, and a timed-out task must never be joined.
    drop(worker);
    result
}

/// The result of a bounded command. `Uncertain` means the command could not be confirmed fully
/// reaped with all output pipes closed, so an owner must retain any directory it may still use.
pub enum CommandOutcome {
    Complete(Output),
    Uncertain,
}

/// Runs a cleanup/status command within one deadline. A timed-out child is killed and polled for
/// a bounded grace period; unreaped children and unfinished pipe readers are detached.
pub fn run_command_bounded(command: &mut Command, deadline: Instant) -> CommandOutcome {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let Ok(mut child) = command.spawn() else {
        return CommandOutcome::Uncertain;
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = wait_child(&mut child, Instant::now() + Duration::from_secs(1));
        return CommandOutcome::Uncertain;
    };
    run_child_with_output_bounded(child, stdout, stderr, deadline)
}

/// Waits for an already spawned child and drains its supplied output streams within one deadline.
pub fn run_child_with_output_bounded(
    mut child: std::process::Child,
    mut stdout: impl Read + Send + 'static,
    mut stderr: impl Read + Send + 'static,
    deadline: Instant,
) -> CommandOutcome {
    let (stdout_tx, stdout_rx) = mpsc::sync_channel(1);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel(1);
    let stdout_reader = thread::Builder::new()
        .name("robotou-test-stdout".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            let _ = stdout_tx.send(bytes);
        });
    let stderr_reader = thread::Builder::new()
        .name("robotou-test-stderr".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            let _ = stderr_tx.send(bytes);
        });
    let (Ok(stdout_reader), Ok(stderr_reader)) = (stdout_reader, stderr_reader) else {
        let _ = child.kill();
        let _ = wait_child(&mut child, Instant::now() + Duration::from_secs(1));
        return CommandOutcome::Uncertain;
    };
    drop(stdout_reader);
    drop(stderr_reader);

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Err(_) => return CommandOutcome::Uncertain,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let reaped = wait_child(&mut child, Instant::now() + Duration::from_secs(1));
                if !reaped {
                    // Dropping Child and reader handles does not wait for either one.
                    return CommandOutcome::Uncertain;
                }
                return CommandOutcome::Uncertain;
            }
        }
    };
    let Ok(stdout) = stdout_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    else {
        return CommandOutcome::Uncertain;
    };
    let Ok(stderr) = stderr_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    else {
        return CommandOutcome::Uncertain;
    };
    CommandOutcome::Complete(Output {
        status,
        stdout,
        stderr,
    })
}

pub fn wait_server_gone(server_dir: &Path, deadline: Instant) -> bool {
    let lock_path = server_dir.join("server.lock");
    while Instant::now() < deadline {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => {
                if file.try_lock().is_ok() {
                    let _ = file.unlock();
                    return true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => {}
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Feeds PTY output to the emulator and answers the terminal queries the app and the platform
/// send at startup, which a real terminal would answer: cursor position (`CSI 6n`, sent by the
/// Windows console host) and device attributes (`CSI c`, which crossterm waits for when it probes
/// keyboard enhancement).
fn spawn_reader(mut reader: Box<dyn Read + Send>, input: Input, screen: Arc<Mutex<Screen>>) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        // The end of the previous read, so a query split across two reads is still seen.
        let mut tail: Vec<u8> = Vec::new();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            screen.lock().unwrap().process(&buf[..n]);
            let mut window = std::mem::take(&mut tail);
            let carried = window.len();
            window.extend_from_slice(&buf[..n]);
            for (query, answer) in [
                (&b"\x1b[6n"[..], &b"\x1b[1;1R"[..]),
                (&b"\x1b[c"[..], &b"\x1b[?62;22c"[..]),
            ] {
                let found = window
                    .windows(query.len())
                    .enumerate()
                    // A match entirely inside the carried tail was answered last time.
                    .any(|(at, w)| w == query && at + query.len() > carried);
                if found {
                    let mut input = input.lock().unwrap();
                    let _ = input.write_all(answer);
                    let _ = input.flush();
                }
            }
            let keep = window.len().saturating_sub(8);
            tail = window[keep..].to_vec();
        }
    });
}

#[derive(Default)]
struct ScratchState {
    users: AtomicUsize,
    uncertain: AtomicBool,
}

fn scratch_registry() -> &'static Mutex<HashMap<PathBuf, Weak<ScratchState>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<ScratchState>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ScratchUser(Arc<ScratchState>);

impl ScratchUser {
    fn for_path(path: &Path) -> Option<Self> {
        let state = scratch_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(path)?
            .upgrade()?;
        state.users.fetch_add(1, Ordering::SeqCst);
        Some(Self(state))
    }

    fn finish(self, confirmed_gone: bool) {
        if !confirmed_gone {
            self.0.uncertain.store(true, Ordering::SeqCst);
        }
    }
}

impl Drop for ScratchUser {
    fn drop(&mut self) {
        self.0.users.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A fresh, empty directory for one run.
pub struct ScratchDir {
    owner: Option<tempfile::TempDir>,
    state: Arc<ScratchState>,
}

impl Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.owner.as_ref().unwrap().path()
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        self.owner.as_ref().unwrap().path()
    }
}

impl AsRef<OsStr> for ScratchDir {
    fn as_ref(&self) -> &OsStr {
        self.owner.as_ref().unwrap().path().as_os_str()
    }
}

impl ScratchDir {
    /// Retains this directory when a subprocess may still be using it.
    pub fn mark_uncertain(&self) {
        self.state.uncertain.store(true, Ordering::SeqCst);
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let Some(owner) = self.owner.take() else {
            return;
        };
        scratch_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(owner.path());
        let lock_uncertain_or_live = [
            owner.path().join("server.lock"),
            owner.path().join("run/server.lock"),
        ]
        .into_iter()
        .any(|path| {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
            {
                Ok(file) => file.try_lock().is_err(),
                Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            }
        });
        let user_uncertain_or_live = self.state.users.load(Ordering::SeqCst) != 0
            || self.state.uncertain.load(Ordering::SeqCst);
        if lock_uncertain_or_live || user_uncertain_or_live {
            // Never unlink files while a PTY child/server may still own them.
            let _ = owner.keep();
        }
    }
}

pub fn scratch_dir(name: &str) -> ScratchDir {
    let owner = tempfile::Builder::new()
        .prefix(&format!("robotou-pty-{name}-"))
        .tempdir_in(std::env::temp_dir())
        .unwrap();
    let state = Arc::new(ScratchState::default());
    scratch_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(owner.path().to_path_buf(), Arc::downgrade(&state));
    ScratchDir {
        owner: Some(owner),
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn app_teardown_timeout_keeps_its_home_and_project() {
        use std::os::unix::net::UnixListener;

        let project = scratch_dir("teardown-project");
        let home = scratch_dir("teardown-home");
        let project_path = project.to_path_buf();
        let home_path = home.to_path_buf();
        std::fs::write(project.join("project-marker"), "kept").unwrap();
        std::fs::write(home.join("home-marker"), "kept").unwrap();
        let run = home.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let lock = std::fs::File::create(run.join("server.lock")).unwrap();
        lock.lock().unwrap();
        let listener = UnixListener::bind(run.join("server.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listening = Arc::new(AtomicBool::new(true));
        let listening_in_thread = Arc::clone(&listening);
        let fake_server = thread::spawn(move || {
            let mut streams = Vec::new();
            while listening_in_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => streams.push(stream),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let mut app = App::start(&project, &home, "teardown-timeout", true);
        assert_eq!(
            app.users.len(),
            2,
            "the app did not register both directories"
        );
        app.set_teardown_timeout(Duration::from_millis(300));
        drop(app);
        assert!(project.state.uncertain.load(Ordering::SeqCst));
        assert!(home.state.uncertain.load(Ordering::SeqCst));
        assert!(project_path.join("project-marker").exists());
        assert!(home_path.join("home-marker").exists());
        drop(project);
        drop(home);
        assert!(project_path.join("project-marker").exists());
        assert!(home_path.join("home-marker").exists());

        listening.store(false, Ordering::SeqCst);
        assert!(matches!(
            run_cleanup_bounded(
                "robotou-test-fake-server-join",
                Instant::now() + Duration::from_secs(2),
                move || fake_server.join()
            ),
            Some(Ok(()))
        ));
        lock.unlock().unwrap();
        std::fs::remove_dir_all(project_path).unwrap();
        std::fs::remove_dir_all(home_path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_left_open_after_child_exit_is_bounded() {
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
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let since = Instant::now();
        let output = run_child_with_output_bounded(
            child,
            stdout,
            stderr,
            Instant::now() + Duration::from_millis(300),
        );
        assert!(
            matches!(output, CommandOutcome::Uncertain),
            "an inherited pipe was treated as closed"
        );
        assert!(since.elapsed() < Duration::from_secs(2));
        let _ = holder.kill();
        assert!(wait_child(
            &mut holder,
            Instant::now() + Duration::from_secs(2)
        ));
    }

    #[test]
    fn unreadable_lock_is_not_proof_that_a_server_is_gone() {
        let scratch = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        std::fs::create_dir(scratch.path().join("server.lock")).unwrap();
        assert!(!wait_server_gone(
            scratch.path(),
            Instant::now() + Duration::from_millis(50)
        ));
    }
}
